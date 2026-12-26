#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const QUESTION: &str = "Inspect the first page.";
const CARRY: &str = "Include the unread margin.";
const SKILL: &str = "/skill:carry-fixture check the notes";
const ANSWER: &str = "The notes and margin are ready.";
const REFUSAL: &str = r#"{"error":{"message":"fixture refused"}}"#;
const DIAGNOSTIC: &str = r#"OpenAI API error (400): {"error":{"message":"fixture refused"}}"#;

fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(result) = ready() {
            return result;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Terminal {
    child: Child,
    master: File,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    fn start(home: &Path, session: &str, server: &TcpListener) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: successful openpty returns two new, owned descriptors.
        let (master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut::<libc::termios>(),
                    &mut size
                ),
                0
            );
            let master = File::from_raw_fd(master);
            let slave = File::from_raw_fd(slave);
            for file in [&master, &slave] {
                assert_eq!(
                    libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                    0
                );
            }
            (master, slave)
        };
        let child = Command::new(env!("CARGO_BIN_EXE_waing"))
            .args([
                "--provider",
                "openai-loopback",
                "--model",
                "window-unknown-1",
                "--session",
                session,
                "--approve",
            ])
            .env_clear()
            .env("HOME", home)
            .env("TERM", "xterm-256color")
            .env(
                "WAING_TEST_LOOPBACK_PORT",
                server.local_addr().unwrap().port().to_string(),
            )
            .current_dir(home)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave))
            .spawn()
            .unwrap();
        let output = Arc::new(Mutex::new(Vec::new()));
        let (mut reader, log) = (master.try_clone().unwrap(), output.clone());
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = reader.read(&mut bytes) {
                log.lock().unwrap().extend_from_slice(&bytes[..count]);
            }
        });
        let terminal = Self {
            child,
            master,
            output,
        };
        until("initial terminal frame", || {
            String::from_utf8_lossy(&terminal.output.lock().unwrap())
                .contains("\x1b[?2026l")
                .then_some(())
        });
        terminal
    }

    fn submit(&mut self, input: &str) {
        write!(self.master, "{input}\r").unwrap();
    }

    fn visible<'a>(&self, expected: &[&'a str]) -> Vec<&'a str> {
        let bytes = self.output.lock().unwrap();
        String::from_utf8_lossy(&bytes)
            .split(['\r', '\n'])
            .filter_map(|line| {
                let line = line.strip_prefix("\x1b[2K").unwrap_or(line);
                let line = line.strip_suffix("\x1b[0m\x1b]8;;\x07")?;
                expected.iter().copied().find(|expected| *expected == line)
            })
            .collect()
    }

    fn wait_line(&self, line: &str) {
        until(line, || (!self.visible(&[line]).is_empty()).then_some(()));
    }

    fn exit(&mut self, server: &TcpListener) {
        self.submit("/exit");
        let status = until("terminal exit", || self.child.try_wait().unwrap());
        assert_eq!(status.code(), Some(0));
        assert_eq!(
            server.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "an extra provider request escaped after the expected exchange",
        );
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn request(server: &TcpListener) -> (TcpStream, Value) {
    let mut socket = until("provider request", || match server.accept() {
        Ok((socket, _)) => Some(socket),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(error) => panic!("accept loopback connection: {error}"),
    });
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(&mut socket);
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

fn refuse(mut socket: TcpStream) {
    write!(
        socket,
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{REFUSAL}",
        REFUSAL.len()
    ).unwrap();
}

fn answer(mut socket: TcpStream, text: &str) {
    let delta = json!({"type":"response.output_text.delta","delta":text});
    let complete = json!({"type":"response.completed","response":{"id":"resp","status":"completed",
        "output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}});
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\ndata: {complete}\n\n"
    ).unwrap();
}

fn role_text(row: &Value) -> (&str, String) {
    let role = row["role"].as_str().unwrap();
    let text = match row["content"].as_str() {
        Some(text) => text.to_owned(),
        None => row["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| part["text"].as_str().unwrap())
            .collect(),
    };
    (role, text)
}

fn conversation(request: &Value) -> Vec<(&str, String)> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| !matches!(row["role"].as_str(), Some("system" | "developer")))
        .map(role_text)
        .collect()
}

fn seed(home: &Path, file: &Path, id: &str) -> Value {
    let header = json!({"type":"session","version":3,"id":id,"cwd":home,
        "timestamp":"2026-12-18T00:00:00.000Z"});
    fs::write(file, format!("{header}\n")).unwrap();
    header
}

fn saved(file: &Path, header: &Value) -> Vec<Value> {
    let text = fs::read_to_string(file).unwrap();
    let mut rows = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    assert_eq!(rows.next().as_ref(), Some(header));
    let mut ids = HashSet::new();
    let mut previous_id = Value::Null;
    let mut messages = Vec::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .expect("saved entry must have a nonempty string id");
        assert!(ids.insert(id.to_owned()), "duplicate saved entry id: {id}");
        assert_eq!(
            row.get("parentId"),
            Some(&previous_id),
            "saved parent for {id}"
        );
        previous_id = row["id"].clone();
        if matches!(row["type"].as_str(), Some("message" | "compaction")) {
            messages.push(row);
        }
    }
    messages
}

fn operation(row: &Value) -> &str {
    row["nativeOperation"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap()
}

#[test]
fn a_busy_skill_receives_unread_steering_once_after_settlement() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let original = home.join("origin.jsonl");
    let other = home.join("other.jsonl");
    let origin_header = seed(&home, &original, "origin");
    let other_header = seed(&home, &other, "other");
    let other_before = fs::read(&other).unwrap();
    let skill = home.join(".waing/agent/skills/carry-fixture/SKILL.md");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    let metadata = "---\nname: carry-fixture\ndescription: Inspect the notes.\n---\n";
    fs::write(&skill, format!("{metadata}# Before queueing\n")).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let mut terminal = Terminal::start(&home, "origin.jsonl", &server);
    terminal.submit(QUESTION);
    let (first, initial) = request(&server);
    assert_eq!(conversation(&initial), [("user", QUESTION.into())]);
    let before = saved(&original, &origin_header);
    let [question] = before.as_slice() else {
        panic!("expected only the active question")
    };
    assert_eq!(role_text(&question["message"]), ("user", QUESTION.into()));

    let accepted = "Steering accepted for the current turn";
    let queued = "Queued input for the next turn";
    terminal.submit(CARRY);
    terminal.wait_line(accepted);
    terminal.submit(SKILL);
    terminal.wait_line(queued);
    assert_eq!(saved(&original, &origin_header), before);
    fs::write(&skill, format!("{metadata}# Read at admission\n")).unwrap();
    refuse(first);

    let (successor, next) = request(&server);
    let expanded = format!(
        "<skill name=\"carry-fixture\" location=\"{}\">\nReferences are relative to {}.\n\n# Read at admission\n</skill>\n\ncheck the notes",
        skill.display(),
        skill.parent().unwrap().display()
    );
    assert_eq!(
        conversation(&next),
        [("user", expanded.clone()), ("user", CARRY.into())],
        "queued skill must receive unread steering once after expansion",
    );
    let in_flight = saved(&original, &origin_header);
    assert!(in_flight.starts_with(&before));
    let [question, failed, skill, carry] = in_flight.as_slice() else {
        panic!("expected the failed exchange, one skill and one carried user row");
    };
    assert_eq!(role_text(&failed["message"]), ("assistant", String::new()));
    assert_eq!(failed["message"]["stopReason"], "error");
    assert_eq!(failed["message"]["errorMessage"], DIAGNOSTIC);
    assert_eq!(role_text(&skill["message"]), ("user", expanded));
    assert_eq!(role_text(&carry["message"]), ("user", CARRY.into()));
    assert_eq!(operation(failed), operation(question));
    assert_ne!(operation(skill), operation(question));
    assert_eq!(operation(carry), operation(skill));

    answer(successor, ANSWER);
    terminal.wait_line(ANSWER);
    let steering_echo = format!("> {CARRY}");
    let skill_echo = format!("> {SKILL}");
    let error = format!("Error: {DIAGNOSTIC}");
    let visible = [
        steering_echo.as_str(),
        accepted,
        skill_echo.as_str(),
        queued,
        &error,
        ANSWER,
    ];
    assert_eq!(terminal.visible(&visible), visible);
    terminal.exit(&server);

    let settled = saved(&original, &origin_header);
    assert!(settled.starts_with(&in_flight));
    let [reply] = &settled[in_flight.len()..] else {
        panic!("expected one settled skill reply")
    };
    assert_eq!(role_text(&reply["message"]), ("assistant", ANSWER.into()));
    assert_eq!(operation(reply), operation(skill));
    let origin_after = fs::read(&original).unwrap();
    assert_eq!(fs::read(&other).unwrap(), other_before);

    let mut separate = Terminal::start(&home, "other.jsonl", &server);
    separate.submit("Read the other chat.");
    let (reply, next) = request(&server);
    assert_eq!(
        conversation(&next),
        [("user", "Read the other chat.".into())]
    );
    answer(reply, "The other chat is ready.");
    separate.wait_line("The other chat is ready.");
    separate.exit(&server);
    assert_eq!(
        saved(&other, &other_header)
            .iter()
            .map(|row| role_text(&row["message"]))
            .collect::<Vec<_>>(),
        [
            ("user", "Read the other chat.".into()),
            ("assistant", "The other chat is ready.".into())
        ],
    );
    assert_eq!(fs::read(&original).unwrap(), origin_after);
}
