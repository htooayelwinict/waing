use super::Terminal;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    time::{Duration, Instant},
};

const QUESTION: &str = "Read the initial page.";
const FIRST: &str = "I read the initial page.";
const STEERING: &str = "Focus on the margin.";
const FINAL: &str = "I read the margin.";
const RESUME: &str = "Describe the margin again.";
const LAST: &str = "I described the margin again.";
const SUMMARY: &str = "## Goal\nPreserve the page findings.";

fn start(home: &Path, server: &TcpListener) -> Terminal {
    let port = server.local_addr().unwrap().port().to_string();
    let terminal = Terminal::with(
        home,
        &[
            "--provider",
            "openai-loopback",
            "--model",
            "window-unknown-1",
            "--session",
            "chat.jsonl",
            "--approve",
        ],
        &[("WAING_TEST_LOOPBACK_PORT", &port)],
    );
    terminal.wait("terminal ready", Terminal::raw);
    terminal
}

fn next_request(server: &TcpListener) -> (TcpStream, Value) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let (socket, _) = loop {
        match server.accept() {
            Ok(connection) => break connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "provider request did not arrive");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept loopback connection: {error}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(&socket);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).unwrap();
    (socket, serde_json::from_slice(&body).unwrap())
}

fn answer(mut socket: TcpStream, text: &str) {
    let delta = json!({"type":"response.output_text.delta","delta":text});
    let complete = json!({"type":"response.completed","response":{"id":"resp","status":"completed",
        "output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}});
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\ndata: {complete}\n\n").unwrap();
}

fn refuse(mut socket: TcpStream) {
    let error = json!({"error":{"message":"Your input exceeds the context window of this model.",
        "type":"invalid_request_error","param":"input","code":"context_length_exceeded"}});
    let body = error.to_string();
    write!(socket, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
}

fn submit_while_busy(terminal: &mut Terminal, input: &str) {
    let mark = terminal.seen.lock().unwrap().len();
    let echo = format!("> {input}\x1b[0m\x1b]8;;\x07");
    terminal.press(&format!("{input}\r"));
    terminal.wait("committed input echo", |terminal| {
        let seen = terminal.seen.lock().unwrap();
        String::from_utf8_lossy(&seen[mark..])
            .split(['\r', '\n'])
            .any(|row| row.strip_prefix("\x1b[2K").unwrap_or(row) == echo)
    });
}

fn finish(terminal: &mut Terminal, answer: &str, server: &TcpListener) {
    terminal.wait("final answer", |t| t.text().contains(answer));
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));
    assert_eq!(
        server.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "additional request after the expected exchange",
    );
}

fn role_text(row: &Value) -> (String, String) {
    let role = row["role"].as_str().unwrap().to_owned();
    let text = if let Some(text) = row["content"].as_str() {
        text.to_owned()
    } else {
        row["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["text"].as_str().unwrap())
            .collect()
    };
    (role, text)
}

fn conversation(request: &Value) -> Vec<(String, String)> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| !matches!(row["role"].as_str(), Some("developer" | "system")))
        .map(role_text)
        .collect()
}

fn rows(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| matches!(row["type"].as_str(), Some("message" | "compaction")))
        .collect()
}

fn operation(row: &Value) -> &str {
    row["nativeOperation"].as_str().unwrap()
}

#[test]
fn a_busy_skill_starts_one_fresh_turn_with_one_expansion() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let skill = home.join(".waing/agent/skills/queue-fixture/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(&skill, "---\nname: queue-fixture\ndescription: Exercise the generic skill command queue.\n---\n# Queue fixture\n").unwrap();
    let file = home.join("chat.jsonl");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let mut terminal = start(&home, &server);
    terminal.press(&format!("{QUESTION}\r"));
    let (first, initial) = next_request(&server);
    let before = rows(&file);
    assert_eq!(before.len(), 1);
    submit_while_busy(&mut terminal, "/skill:queue-fixture inspect next");
    assert_eq!(rows(&file), before);
    answer(first, FIRST);

    let (second, next) = next_request(&server);
    let active = conversation(&next);
    let expanded = format!(
        "<skill name=\"queue-fixture\" location=\"{}\">\nReferences are relative to {}.\n\n# Queue fixture\n</skill>\n\ninspect next",
        skill.display(),
        skill.parent().unwrap().display(),
    );
    assert_eq!(conversation(&initial), [("user".into(), QUESTION.into())]);
    assert_eq!(
        active,
        [
            ("user".into(), QUESTION.into()),
            ("assistant".into(), FIRST.into()),
            ("user".into(), expanded.clone()),
        ]
    );
    let in_flight = rows(&file);
    assert_eq!(in_flight.len(), 3);
    assert_eq!(
        role_text(&in_flight[2]["message"]),
        ("user".into(), expanded)
    );
    assert_eq!(operation(&in_flight[1]), operation(&in_flight[0]));
    assert_ne!(operation(&in_flight[2]), operation(&in_flight[0]));
    answer(second, FINAL);
    finish(&mut terminal, FINAL, &server);
    let settled = rows(&file);
    assert!(settled.starts_with(&in_flight));
    assert_eq!(settled.len(), 4);
    assert_eq!(operation(&settled[3]), operation(&in_flight[2]));
}

#[test]
fn steering_survives_an_overflow_cut_with_the_python_summary_and_context() {
    let oracle: Value = serde_json::from_str(include_str!("busy-python-context.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let file = home.join("chat.jsonl");
    let timestamp = "2026-12-18T00:00:00.000Z";
    let mut seed =
        vec![json!({"type":"session","version":3,"id":"long","cwd":home,"timestamp":timestamp})];
    for index in 0usize..8 {
        let (role, label) = if index % 2 == 0 {
            ("user", "question")
        } else {
            ("assistant", "answer")
        };
        let text = if index < 5 {
            format!("old {label} {index} {}", "x".repeat(1400))
        } else {
            format!("old {label} {index}")
        };
        seed.push(json!({"type":"message","id":format!("e{index}"),
            "parentId":index.checked_sub(1).map(|parent| format!("e{parent}")), "timestamp":timestamp,
            "message":{"role":role,"content":[{"type":"text","text":text}],"stopReason":"stop"}}));
    }
    let before: String = seed.iter().map(|row| format!("{row}\n")).collect();
    std::fs::write(&file, &before).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let mut terminal = start(&home, &server);
    let turn_context = [
        ("user".to_owned(), QUESTION.to_owned()),
        ("assistant".to_owned(), FIRST.to_owned()),
        ("user".to_owned(), STEERING.to_owned()),
    ];
    let mut raw_context: Vec<_> = seed[1..]
        .iter()
        .map(|row| role_text(&row["message"]))
        .collect();
    terminal.press(&format!("{QUESTION}\r"));
    let (first, initial_request) = next_request(&server);
    raw_context.push(turn_context[0].clone());
    assert_eq!(conversation(&initial_request), raw_context);
    submit_while_busy(&mut terminal, STEERING);
    answer(first, FIRST);

    let (overflow, refused_request) = next_request(&server);
    let delivered = rows(&file);
    let [question, first_answer, steering] = &delivered[8..] else {
        panic!("expected three delivered rows");
    };
    assert_eq!(
        [question, first_answer, steering].map(|row| role_text(&row["message"])),
        turn_context
    );
    let original_operation = operation(question);
    assert_eq!(
        operation(steering),
        original_operation,
        "steering started a fresh operation"
    );
    assert_eq!(operation(first_answer), original_operation);
    raw_context.extend_from_slice(&turn_context[1..]);
    assert_eq!(conversation(&refused_request), raw_context);
    refuse(overflow);

    let (summarizer, summary_request) = next_request(&server);
    let [(role, prompt)]: [(String, String); 1] =
        conversation(&summary_request).try_into().unwrap();
    assert_eq!(role, "user");
    let temporal = "TEMPORAL ANCHORING: The current date is ";
    let date = &prompt.split_once(temporal).unwrap().1[..10];
    assert!(
        date.bytes()
            .enumerate()
            .all(|(i, c)| if matches!(i, 4 | 7) {
                c == b'-'
            } else {
                c.is_ascii_digit()
            })
    );
    // The recorded prompt ends on old question 2. Rust now marks this
    // boundary explicitly. Keep the historical prefix comparison exact.
    let boundary = "\n\nThe supplied history ends on a user message with no reply in this excerpt. Record its unfulfilled requests under Historical Pending User Asks. An earlier reply to a similar request cannot establish completion here. Leave later outcomes to the retained conversation. Preserve the original scope of project-wide constraints.";
    assert_eq!(
        prompt.strip_suffix(boundary).expect("missing cut boundary"),
        oracle["summary_prompt"]
            .as_str()
            .unwrap()
            .replace("{today}", date)
    );
    answer(summarizer, SUMMARY);

    let (retry, retry_request) = next_request(&server);
    let cut_rows = rows(&file);
    assert!(cut_rows.starts_with(&delivered));
    let [failed, cut] = &cut_rows[11..] else {
        panic!("expected a refused response then one cut");
    };
    assert_eq!(failed["message"]["stopReason"], "error");
    assert_eq!(operation(failed), original_operation);
    assert_eq!(failed["parentId"], steering["id"]);
    assert_eq!(cut["type"], "compaction");
    assert_eq!(operation(cut), original_operation);
    assert_eq!(cut["parentId"], steering["id"]);
    assert_eq!(cut["firstKeptEntryId"], oracle["first_kept"]);
    assert_eq!(cut["summary"], SUMMARY);
    let kept = seed[1..]
        .iter()
        .position(|row| row["id"] == oracle["first_kept"])
        .unwrap();
    let mut expected = vec![serde_json::from_value(oracle["summary_context"].clone()).unwrap()];
    expected.extend_from_slice(&raw_context[kept..]);
    assert_eq!(conversation(&retry_request), expected);
    answer(retry, FINAL);
    finish(&mut terminal, FINAL, &server);
    let settled = rows(&file);
    assert!(settled.starts_with(&cut_rows));
    let [retry_answer] = &settled[cut_rows.len()..] else {
        panic!("expected one successful retry answer");
    };
    assert_eq!(retry_answer["parentId"], cut["id"]);
    assert_eq!(operation(retry_answer), original_operation);
    assert_eq!(
        role_text(&retry_answer["message"]),
        ("assistant".into(), FINAL.into())
    );
    assert!(std::fs::read_to_string(&file).unwrap().starts_with(&before));

    let mut reopened = start(&home, &server);
    reopened.press(&format!("{RESUME}\r"));
    let (resume, request) = next_request(&server);
    expected.extend([
        ("assistant".into(), FINAL.into()),
        ("user".into(), RESUME.into()),
    ]);
    assert_eq!(conversation(&request), expected);
    answer(resume, LAST);
    finish(&mut reopened, LAST, &server);
}
