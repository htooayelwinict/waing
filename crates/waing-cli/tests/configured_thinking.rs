//! Request capture for thinking on a user-configured Responses endpoint.
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let time = deadline.saturating_duration_since(Instant::now());
    if time.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "configured Responses fixture timed out",
        ));
    }
    Ok(time.max(Duration::from_millis(1)))
}

struct RequestReader {
    socket: TcpStream,
    deadline: Instant,
}

impl Read for RequestReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.socket.read(buf)
    }
}

type CapturedRequest = (String, Value);

fn capture_request(socket: TcpStream, deadline: Instant) -> io::Result<Option<CapturedRequest>> {
    socket.set_nonblocking(false)?;
    let mut reader = BufReader::new(RequestReader { socket, deadline });
    let mut head = String::new();
    loop {
        let start = head.len();
        if reader.read_line(&mut head)? == 0 {
            if head.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "partial request headers",
            ));
        }
        if &head[start..] == "\r\n" {
            break;
        }
    }
    let len: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")?
                .parse()
                .ok()
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing content length"))?;
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    let body = serde_json::from_slice::<Value>(&body)?;

    let mut socket = reader.into_inner().socket;
    socket.set_write_timeout(Some(remaining(deadline)?))?;
    let event = json!({"type":"response.completed","response":{
        "status":"completed","output":[{"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":"matched"}]}]
    }});
    let reply = write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n"
    );
    // An extra request can already be complete when the exiting child closes its socket.
    if let Err(err) = reply
        && !matches!(
            err.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        )
    {
        return Err(err);
    }
    Ok(Some((head, body)))
}

fn capture_through_exit(
    listener: &TcpListener,
    child: &mut Child,
) -> io::Result<(ExitStatus, Vec<CapturedRequest>)> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut captured = Vec::new();
    loop {
        remaining(deadline)?;
        // Check exit before accept so any requests queued at exit are drained.
        let status = child.try_wait()?;
        match listener.accept() {
            Ok((socket, _)) => {
                // The transport opens a fresh connection for each request.
                let request_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
                captured.extend(capture_request(socket, request_deadline)?);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if let Some(status) = status {
                    return Ok((status, captured));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
}

fn request(reasoning: bool, thinking: Option<&str>) -> Value {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    for dir in [agent.parent().unwrap(), agent.as_path()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    fs::write(
        agent.join("models.json"),
        json!({"providers": {"custom-demo": {
            "api": "openai-responses",
            "baseUrl": format!("http://{addr}/custom/v1"),
            "apiKey": "$DEMO_KEY",
            "headers": {"X-Tenant": "provider"},
            "models": [{
                "id": "demo",
                "reasoning": reasoning,
                "thinkingLevelMap": {"high": "medium"},
                "headers": {"X-Tenant": "${DEMO_TENANT}"}
            }]
        }}})
        .to_string(),
    )
    .unwrap();

    let stdout = home.path().join("stdout");
    let mut cli = Command::new(env!("CARGO_BIN_EXE_waing"));
    cli.env_clear()
        .env("HOME", home.path())
        .env("DEMO_KEY", "fixture-env-only")
        .env("DEMO_TENANT", "fixture-tenant")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(Stdio::null())
        .args([
            "--model",
            "custom-demo/demo",
            "--no-tools",
            "--no-session",
            "--approve",
        ]);
    if let Some(level) = thinking {
        cli.args(["--thinking", level]);
    }
    let mut child = cli.arg("hello").spawn().unwrap();
    let capture = capture_through_exit(&listener, &mut child);
    if capture.is_err() {
        let _ = child.kill();
        child.wait().expect("reap configured Responses CLI");
    }
    let (status, mut captured) = capture.expect("capture configured Responses requests");
    assert_eq!(
        captured.len(),
        1,
        "expected one request through CLI exit ({status})"
    );
    assert!(
        status.success(),
        "configured Responses turn failed ({status})"
    );
    assert!(fs::read_to_string(stdout).unwrap().contains("matched"));
    let (head, body) = captured.pop().unwrap();
    assert!(head.starts_with("POST /custom/v1/responses HTTP/"));
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case("Authorization: Bearer fixture-env-only"))
    );
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case("X-Tenant: fixture-tenant"))
    );
    assert_eq!(body["model"], "demo");
    let users: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .cloned()
        .collect();
    assert_eq!(
        users,
        [json!({"role":"user","content":[{"type":"input_text","text":"hello"}]})]
    );
    body
}

#[test]
fn configured_responses_maps_explicit_thinking_effort() {
    let body = request(true, Some("high"));
    assert_eq!(
        body.get("reasoning"),
        Some(&json!({"effort":"medium","summary":"auto"}))
    );
    assert_eq!(
        body.get("include"),
        Some(&json!(["reasoning.encrypted_content"]))
    );
}

#[test]
fn configured_responses_defaults_to_off_without_thinking_flag() {
    let body = request(true, None);
    assert_eq!(body.get("reasoning"), Some(&json!({"effort":"none"})));
    assert!(body.get("include").is_none());
}

#[test]
fn configured_responses_omits_reasoning_for_a_nonreasoning_model() {
    let body = request(false, Some("high"));
    assert!(body.get("reasoning").is_none());
    assert!(body.get("include").is_none());
}
