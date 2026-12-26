//! Session changes over stdin must preserve subsequent buffered lines.
use std::{
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

#[test]
fn saved_model_on_resume_respects_startup_choice_and_the_selected_profile() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let root = home.join("sessions");
    let path = root.join("old.jsonl");
    let mut file = waing_host::contracts::sessions::Session::create(&path,
        home.to_str().unwrap(), "old").unwrap();
    let first = "gpt-5.4";
    let second = "gpt-5.4-mini";
    file.append_entry(serde_json::json!({"type":"model_change","provider":"openai","modelId":second})).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let run = |flags:&[&str], input:&str| {
        let bin = std::env::var_os("WAING_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
        let mut child = Command::new(bin)
            .env_clear().env("HOME", &home).current_dir(&home)
            .env("WAING_CODING_AGENT_SESSION_DIR", &root)
            .env("OPENAI_API_KEY", "synthetic-loopback-only")
            .env("WAING_TEST_LOOPBACK_PORT", listener.local_addr().unwrap().port().to_string())
            .args(["--provider","openai","--approve"]).args(flags)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for arg in ["--continue","--resume"] {
        assert!(run(&[arg],"/session\n/exit\n").contains(&format!("Model: openai/{second}")));
    }
    let path = path.to_str().unwrap();
    let explicit = run(&["--session",path,"--model",first],"/session\n/exit\n");
    assert!(explicit.lines().any(|line| line.ends_with(&format!("Model: openai/{first}"))));
    let restored = run(&["--session",path],"/session\n/exit\n");
    assert!(restored.contains(&format!("Model: openai/{second}")));
    let switched = run(&["--session",path],&format!("/model {first}\n/session\n/exit\n"));
    assert!(switched.lines().any(|line| line.ends_with(&format!("Model: openai/{first}"))));
    let rows = std::fs::read_to_string(path).unwrap();
    assert_eq!(rows.matches("model_change").count(), 2);
    let resumed = run(&["--session","sessions/new.jsonl","--model",second], "/resume\n1\n/session\n/exit\n");
    assert!(resumed.lines().any(|line| line.ends_with(&format!("Model: openai/{first}"))));
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn piped_resume_continues_in_the_selected_chat() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let safe = home
        .to_str()
        .unwrap()
        .trim_start_matches('/')
        .replace('/', "-");
    let folder = home.join(format!(".waing/agent/sessions/--{safe}--"));
    std::fs::create_dir_all(&folder).unwrap();
    let previous = folder.join("old.jsonl");
    let header = serde_json::json!({
        "type":"session","version":3,"id":"previous","cwd":home,"timestamp":"2026-12-18T00:00:00.000Z"
    });
    std::fs::write(&previous, format!("{header}\n")).unwrap();
    let bin = std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
    let mut child = Command::new(bin)
        .env_clear()
        .env("HOME", &home)
        .current_dir(&home)
        .args(["--offline", "--tools", "echo", "--session", "fresh.jsonl"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/resume\n1\nafter switching\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Resumed session: previous"), "{text}");
    let old = std::fs::read_to_string(previous).unwrap();
    let fresh = std::fs::read_to_string(home.join("fresh.jsonl")).unwrap();
    assert!(old.contains("after switching"));
    assert!(!fresh.contains("after switching"));
    for log in [&old, &fresh] {
        assert!(!log.contains("/resume"));
    }
}

#[test]
fn piped_compact_keeps_an_empty_chat_without_a_model_request() {
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let bin = std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
    let mut child = Command::new(bin)
        .env_clear()
        .env("HOME", home.path())
        .env("OPENAI_API_KEY", "synthetic-loopback-only")
        .env(
            "WAING_TEST_LOOPBACK_PORT",
            listener.local_addr().unwrap().port().to_string(),
        )
        .current_dir(home.path())
        .args([
            "--provider",
            "openai",
            "--model",
            "gpt-5.4",
            "--approve",
            "--session",
            "empty.jsonl",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/compact\n/exit\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("No changes from compression: 0 messages"),
        "{text}"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
