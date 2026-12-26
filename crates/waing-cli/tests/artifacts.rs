//! Session-scoped artifact reads through a real CLI turn and a loopback provider.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
use waing_host::{
    artifacts::{Limits, Producer, Store},
    contracts::sessions::Session,
};

fn read(home: &Path, session: &Path, id: &str) -> String {
    read_with(home, session, json!({"path":id, "byte_limit":2}))
}

fn read_with(home: &Path, session: &Path, args: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let args = args.to_string();
    let (send, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for choice in [
            json!({"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":args}}]},"finish_reason":"tool_calls"}),
            json!({"delta":{"content":"done"},"finish_reason":"stop"}),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = BufReader::new(&socket);
            let len = request
                .by_ref()
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .filter_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                })
                .last()
                .unwrap();
            let mut body = vec![0; len];
            request.read_exact(&mut body).unwrap();
            send.send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\n", json!({"choices":[choice]})).unwrap();
        }
    });

    let bin = std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
    let out = Command::new(bin)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null())
        .args([
            "--provider",
            "groq-loopback",
            "--model",
            "llama-3.1-8b-instant",
            "--approve",
            "--tools",
            "read",
            "--session",
        ])
        .arg(session)
        .arg("read the output")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    let first = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(first["tools"][0]["function"]["name"], "read");
    let second = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let reply = second["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(reply["role"], "tool");
    reply["content"].as_str().unwrap().to_owned()
}

#[test]
fn resumed_read_prefers_its_own_artifact_to_a_workspace_namesake() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let agent = home.join(".waing/agent");
    let catalog = agent.join("sessions");
    fs::create_dir_all(catalog.join("project")).unwrap();
    let first = catalog.join("project/first.jsonl");
    let second = catalog.join("project/second.jsonl");
    for (file, name) in [(&first, "first"), (&second, "second")] {
        Session::create(file, home.to_str().unwrap(), name).unwrap();
    }
    let store = Store::new(&agent, &catalog, Limits::default()).unwrap();
    let id = store
        .promote(
            "project/first.jsonl",
            "A🌿B".as_bytes(),
            "output",
            Producer::default(),
            true,
            1,
        )
        .unwrap();
    fs::write(home.join(&id), "decoy").unwrap();
    // Python tools/read.py:438-443 and 476-509. Only the owning session
    // resolves the ID. A partial UTF-8 code point is left for the next page.
    assert_eq!(
        read(&home, &second, &id),
        "de\n\n[Showing bytes 0-1 of 5. Use byte_offset=2 to continue.]"
    );
    assert_eq!(
        read(&home, &first, &id),
        "A\n\n[Showing bytes 0-0 of 6. Use byte_offset=1 to continue.]"
    );
    // The same session spelled another way is still the owner.
    let spelled = catalog.join("project/../project/first.jsonl");
    assert!(read(&home, &spelled, &id).starts_with("A\n\n[Showing bytes 0-0 of 6."));
    // Python tools/read.py:115-139: with both line and byte arguments a
    // registered ID keeps the byte ones and a file keeps the line ones.
    let both = json!({"path":id, "offset":1, "limit":1, "byte_offset":1, "byte_limit":5});
    assert_eq!(
        read_with(&home, &first, both.clone()),
        "🌿B\n\n[Showing bytes 1-5 of 6. End of file.]"
    );
    assert_eq!(read_with(&home, &second, both), "decoy");
    // Without a namesake the owner still reads it, and the other session
    // finds no such file.
    fs::remove_file(home.join(&id)).unwrap();
    assert!(read(&home, &first, &id).starts_with("A\n\n[Showing bytes 0-0 of 6."));
    assert!(!read(&home, &second, &id).contains("Showing bytes"));
}
