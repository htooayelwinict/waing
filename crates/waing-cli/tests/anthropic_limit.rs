#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! `--provider anthropic` through the program, against a local fake provider:
//! the request the Python reference sent on the live run of 2026-12-18
//! (`fixtures/anthropic_python_request.json`, WP5-F1 and W5-K1), and the
//! output limit after a refusal that names the room left. No network.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
};

/// Not a credential. The loopback client never sends it anywhere.
const GIVEN: &str = "synthetic-given-key-for-tests";

fn bin() -> PathBuf {
    std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into())
}

/// Each request gets the next reply, written as it is.
fn serve(replies: Vec<String>) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    std::thread::spawn(move || {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let (mut head, mut byte) = (vec![], [0]);
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    return;
                }
                head.push(byte[0]);
            }
            let length: usize = String::from_utf8(head)
                .unwrap()
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            log.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
            let _ = socket.write_all(reply.as_bytes());
        }
    });
    (port, seen)
}
fn said(text: &str) -> String {
    let mut reply =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_owned();
    for frame in [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ] {
        reply.push_str(&format!("data: {frame}\n\n"));
    }
    reply
}
fn refused(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
fn run(port: u16, prompt: &str) -> (tempfile::TempDir, Output) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let out = Command::new(bin())
        .args([
            "--provider", "anthropic", "--model", "claude-haiku-5-5", "--approve",
            "--no-session", "--tools", "read", prompt,
        ])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .env("ANTHROPIC_API_KEY", GIVEN)
        .current_dir(&home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (dir, out)
}

#[test]
fn the_first_request_is_the_one_the_reference_sends() {
    let python: Value =
        serde_json::from_str(include_str!("fixtures/anthropic_python_request.json")).unwrap();
    let prompt = python["messages"][0]["content"][0]["text"].as_str().unwrap();
    let (port, seen) = serve(vec![said("charlie")]);
    let (_dir, out) = run(port, prompt);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), "charlie");
    let mut rust = seen.lock().unwrap()[0].clone();
    assert_eq!(rust["max_tokens"], 128_000, "the model's own limit, as Python computes it");
    assert_eq!(rust["max_tokens"], python["max_tokens"]);
    // The system text names this run's folder and date, so only its shape and
    // its opening are compared.
    let mut python = python;
    let (ours, theirs) = (rust["system"].take(), python["system"].take());
    assert_eq!(ours.as_array().map(Vec::len), Some(1), "{ours}");
    assert_eq!(ours[0]["type"], theirs[0]["type"]);
    assert_eq!(ours[0]["cache_control"], theirs[0]["cache_control"]);
    let opening = "You are an expert coding assistant operating inside Waing";
    for text in [&ours[0]["text"], &theirs[0]["text"]] {
        assert!(text.as_str().unwrap().starts_with(opening), "{text}");
    }
    // Everything else is the same request: model, messages, tools, stream.
    assert_eq!(rust, python);
    assert!(!seen.lock().unwrap()[0].to_string().contains(GIVEN));
}

#[test]
fn a_refusal_that_names_the_room_left_lowers_the_limit_and_the_turn_goes_on() {
    let cap = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 128000 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000"}}"#;
    let (port, seen) = serve(vec![refused("400 Bad Request", cap), said("after")]);
    let (_dir, out) = run(port, "hello");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), "after");
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "{out:?}");
    assert_eq!(bodies[0]["max_tokens"], 128_000);
    assert_eq!(bodies[1]["max_tokens"], 2_000);
    assert_eq!(bodies[1]["messages"], bodies[0]["messages"], "the same request");
}

/// `--provider openai` through the program (L1-1, L1-2): the chat's ID is the
/// cache key and the affinity headers of every request, the limit and the word
/// for thinking off go with it, and a new chat has another ID.
#[test]
fn an_openai_chat_sends_its_id_its_limit_and_thinking_off() {
    let openai_said = |text: &str| {
        let mut reply =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_owned();
        for frame in [
            json!({"type":"response.output_text.delta","delta":text}),
            json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
                {"type":"message","content":[{"type":"output_text","text":text}]}]}}),
        ] {
            reply.push_str(&format!("data: {frame}\n\n"));
        }
        reply
    };
    let mut keys = vec![];
    for _ in 0..2 {
        let (port, seen) = serve(vec![openai_said("hi")]);
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let out = Command::new(bin())
            .args(["--provider", "openai", "--model", "gpt-5.4", "--approve", "--tools", "read", "hello"])
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
            .env("OPENAI_API_KEY", GIVEN)
            .current_dir(&home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let body = seen.lock().unwrap()[0].clone();
        assert_eq!(body["max_output_tokens"], 128_000, "{body}");
        assert_eq!(body["reasoning"], json!({"effort":"none"}));
        let key = body["prompt_cache_key"].as_str().expect("a cache key").to_owned();
        assert!(key.len() >= 8 && key.len() <= 64, "{key}");
        keys.push(key);
    }
    assert_ne!(keys[0], keys[1], "each chat has its own key");
}
