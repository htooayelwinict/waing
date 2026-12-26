//! Request capture through the CLI for a configured Azure Responses model.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

fn capture_request(socket: TcpStream) -> Option<(String, Value)> {
    let timeout = Some(Duration::from_secs(5));
    socket.set_read_timeout(timeout).unwrap();
    socket.set_write_timeout(timeout).unwrap();
    let mut reader = BufReader::new(socket);
    let mut head = String::new();
    loop {
        let start = head.len();
        if reader.read_line(&mut head).unwrap() == 0 {
            // The test connects and immediately closes to release accept if the CLI sent nothing.
            assert!(head.is_empty(), "incomplete CLI request headers");
            return None;
        }
        if &head[start..] == "\r\n" {
            break;
        }
    }
    let len = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")?
                .parse::<usize>()
                .ok()
        })
        .expect("CLI sends a request body");
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();

    let text = "Azure fixture reply";
    let start = json!({"type":"response.output_item.added","output_index":0,"item":{
        "type":"message","id":"msg_fixture","role":"assistant","content":[]
    }});
    let delta = json!({"type":"response.output_text.delta","output_index":0,"delta":text});
    let message = json!({"type":"message","id":"msg_fixture","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text}]});
    let end = json!({"type":"response.output_item.done","output_index":0,"item":message});
    let completed = json!({"type":"response.completed","response":{
        "status":"completed","output":[message]
    }});
    let reply = format!(
        "data: {start}\r\n\r\ndata: {delta}\r\n\r\ndata: {end}\r\n\r\ndata: {completed}\r\n\r\n"
    );
    write!(
        reader.get_mut(),
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
    Some((head, serde_json::from_slice(&body).unwrap()))
}

#[test]
fn configured_azure_responses_forwards_the_selected_thinking_level() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    for dir in [agent.parent().unwrap(), agent.as_path()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    fs::write(
        agent.join("models.json"),
        json!({"providers":{"custom-demo":{
            "api":"azure-openai-responses",
            "baseUrl":format!("http://{addr}/openai/v1"),
            "apiKey":"$DEMO_KEY",
            "models":[{"id":"demo","reasoning":true,"thinkingLevelMap":{"high":"medium"}}]
        }}})
        .to_string(),
    )
    .unwrap();

    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        capture_request(socket)
    });
    let output = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", home.path())
        .env("DEMO_KEY", "fixture-azure-key")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .args([
            "--model",
            "custom-demo/demo",
            "--no-tools",
            "--no-session",
            "--approve",
            "--thinking",
            "high",
            "hello",
        ])
        .output();
    let _ = TcpStream::connect(addr);
    let request = server.join().unwrap();
    let output = output.unwrap();
    assert!(
        output.status.success(),
        "configured Azure CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Azure fixture reply"));
    let (head, body) = request.expect("configured Azure CLI sent a request");
    assert!(head.starts_with("POST /openai/v1/responses?api-version=v1 HTTP/"));
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case("api-key: fixture-azure-key"))
    );
    assert!(
        !head
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("authorization:"))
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
    assert_eq!(
        body["reasoning"],
        json!({"effort":"medium","summary":"auto"}),
        "configured Azure CLI must forward --thinking high through the model's effort map"
    );
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
}
