//! Synthetic provider tool turns through the installed command.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
};

/// Answer each request with the next list of frames and return the bodies.
fn serve(replies: Vec<Vec<Value>>) -> (u16, std::thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let job = std::thread::spawn(move || {
        replies
            .into_iter()
            .map(|frames| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut head = vec![];
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                if frames.is_empty() {
                    let reply = b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n";
                    socket.write_all(reply).unwrap();
                    return serde_json::from_slice(&body).unwrap();
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for f in frames {
                    write!(socket, "data: {f}\n\n").unwrap();
                }
                serde_json::from_slice(&body).unwrap()
            })
            .collect()
    });
    (port, job)
}
fn command(home: &Path, port: u16, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
    command
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null());
    command
}
fn run(home: &Path, port: u16, args: &[&str]) -> Output {
    command(home, port, args).output().unwrap()
}
fn chat_call(name: &str, arguments: Value) -> Vec<Value> {
    vec![
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"}]}),
    ]
}
fn chat_text(text: &str) -> Vec<Value> {
    vec![json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})]
}

#[test]
fn chat_profile_completes_a_local_tool_turn() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("note.txt"), "tulip\n").unwrap();
    let (port, job) = serve(vec![
        chat_call("read", json!({"path":"note.txt"})),
        chat_text("done"),
    ]);
    let out = run(
        home.path(),
        port,
        &[
            "--provider",
            "groq-loopback",
            "--model",
            "llama-3.1-8b-instant",
            "--approve",
            "--tools",
            "read",
            "--session",
            "chat.jsonl",
            "hello",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    let bodies = job.join().unwrap();
    assert_eq!(bodies[0]["tools"][0]["function"]["name"], "read");
    assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 1);
    let last = bodies[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool");
    assert!(last["content"].as_str().unwrap().contains("tulip"));
    let saved = std::fs::read_to_string(home.path().join("chat.jsonl")).unwrap();
    let roles: Vec<_> = saved
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|row| row["type"] == "message")
        .map(|row| row["message"]["role"].clone())
        .collect();
    assert_eq!(roles, ["user", "assistant", "toolResult", "assistant"]);
}
#[test]
fn responses_tools_use_the_same_loop() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("note.txt"), "tulip\n").unwrap();
    let call = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":"{\"path\":\"note.txt\"}","status":"completed"});
    let (port, job) = serve(vec![
        vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":\"note.txt\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":call}),
            json!({"type":"response.completed","response":{"id":"r1","status":"completed","output":[call]}}),
        ],
        vec![
            json!({"type":"response.output_text.delta","delta":"done"}),
            json!({"type":"response.completed","response":{"id":"r2","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]}}),
        ],
    ]);
    let out = run(
        home.path(),
        port,
        &[
            "--provider",
            "openai-loopback",
            "--model",
            "gpt-5.4",
            "--approve",
            "--tools",
            "read",
            "--no-session",
            "hello",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    let bodies = job.join().unwrap();
    assert_eq!(bodies[0]["tools"][0]["name"], "read");
    let last = bodies[1]["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["type"], "function_call_output");
    assert!(last["output"].as_str().unwrap().contains("tulip"));
}
#[test]
fn model_requested_write_is_denied() {
    let home = tempfile::tempdir().unwrap();
    let (port, job) = serve(vec![
        chat_call("write", json!({"path":"owned","content":"x"})),
        chat_text("stopped"),
    ]);
    let out = run(
        home.path(),
        port,
        &[
            "--provider",
            "groq-loopback",
            "--model",
            "llama-3.1-8b-instant",
            "--approve",
            "--tools",
            "write",
            "--no-session",
            "hello",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    job.join().unwrap();
    assert!(!home.path().join("owned").exists());
}
#[test]
fn model_requested_shell_is_denied() {
    let home = tempfile::tempdir().unwrap();
    let (port, job) = serve(vec![
        chat_call("bash", json!({"command":"touch owned"})),
        chat_text("stopped"),
    ]);
    let args = [
        "--provider",
        "groq-loopback",
        "--model",
        "llama-3.1-8b-instant",
        "--approve",
        "--tools",
        "bash",
        "--no-session",
        "hello",
    ];
    assert!(run(home.path(), port, &args).status.success());
    let bodies = job.join().unwrap();
    // It is not offered, and an unsolicited call does nothing.
    assert!(bodies[0]["tools"].as_array().is_none_or(Vec::is_empty));
    assert!(!home.path().join("owned").exists());
}
#[test]
fn profiles_require_approval_and_a_known_name() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &[
            "--provider",
            "groq-loopback",
            "--model",
            "llama-3.1-8b-instant",
            "--no-session",
            "hello",
        ][..],
        &[
            "--provider",
            "unknown-loopback",
            "--model",
            "m",
            "--approve",
            "--no-session",
            "hello",
        ],
        &[
            "--provider",
            "groq",
            "--model",
            "llama-3.1-8b-instant",
            "--approve",
            "--no-session",
            "hello",
        ],
    ] {
        let out = run(home.path(), 9, args);
        assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
    }
}

const CHAT: [&str; 9] = [
    "--provider",
    "groq-loopback",
    "--model",
    "llama-3.1-8b-instant",
    "--approve",
    "--tools",
    "read",
    "--session",
    "chat.jsonl",
];
fn saved(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("chat.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
fn journals(home: &Path) -> usize {
    std::fs::read_dir(home)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".native-")
        })
        .count()
}
/// Die while the provider holds the request that follows a completed tool.
fn die_after_tool(home: &Path) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(CHAT)
        .arg("interrupted")
        .env_clear()
        .env("HOME", home)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let receive = || {
        let (mut socket, _) = listener.accept().unwrap();
        let (mut seen, mut part) = (vec![], [0; 4096]);
        while !String::from_utf8_lossy(&seen).contains("\"stream\":true") {
            let n = socket.read(&mut part).unwrap();
            assert!(n > 0);
            seen.extend_from_slice(&part[..n]);
        }
        (socket, String::from_utf8_lossy(&seen).into_owned())
    };
    let (mut socket, _) = receive();
    let frame = &chat_call("read", json!({"path":"note.txt"}))[0];
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {frame}\n\n"
    )
    .unwrap();
    drop(socket);
    let (_socket, body) = receive();
    assert!(body.contains("tulip"));
    child.kill().unwrap();
    child.wait().unwrap();
}
/// Acceptance 1b. The turn is in the chat as far as it got: the prompt, the
/// call and its result. Each later request carries them as history, once, and
/// the request that was cut off is not made again.
#[test]
fn interrupted_tool_turn_is_reported_until_resolved_and_never_repeated() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("note.txt"), "tulip\n").unwrap();
    die_after_tool(home.path());
    let roles = |home: &Path| -> Vec<Value> {
        let messages = saved(home).into_iter().filter(|r| r["type"] == "message");
        messages.map(|r| r["message"]["role"].clone()).collect()
    };
    assert_eq!(roles(home.path()), ["user", "assistant", "toolResult"]);
    let mut args = CHAT.to_vec();
    args.push("next");
    let markers = |home: &Path| {
        saved(home)
            .iter()
            .filter(|r| r["customType"] == "native_interrupted_turn")
            .count()
    };
    assert_eq!(markers(home.path()), 0);
    // The tool may have had an effect, so only a person can close the turn.
    // Until then each opening says so and names the command, and the turn's
    // record stays.
    for _ in 0..2 {
        let (port, job) = serve(vec![chat_text("ok")]);
        let out = run(home.path(), port, &args);
        assert!(out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.matches("was interrupted").count(), 1, "{out:?}");
        assert!(stderr.contains("waing --resolve-interrupted"), "{out:?}");
        // One request per launch, with the cut turn as history, once.
        let body = job.join().unwrap().remove(0).to_string();
        assert_eq!(body.matches("interrupted").count(), 1, "{body}");
        assert_eq!(body.matches("tulip").count(), 1, "{body}");
        assert_eq!(markers(home.path()), 1);
        assert_eq!(journals(home.path()), 1);
    }
    assert_eq!(
        roles(home.path()),
        ["user", "assistant", "toolResult", "user", "assistant", "user", "assistant"]
    );
    let out = run(home.path(), 9, &["--resolve-interrupted", "chat.jsonl"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(journals(home.path()), 0);
    let (port, job) = serve(vec![chat_text("ok")]);
    let out = run(home.path(), port, &args);
    assert!(out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("interrupted"), "{out:?}");
    job.join().unwrap();
    assert_eq!(markers(home.path()), 1);
    assert_eq!(journals(home.path()), 0);
}
#[test]
fn clean_exit_leaves_no_journal() {
    let home = tempfile::tempdir().unwrap();
    let (port, job) = serve(vec![chat_text("ok")]);
    let mut args = CHAT.to_vec();
    args.push("hello");
    assert!(run(home.path(), port, &args).status.success());
    job.join().unwrap();
    assert_eq!(journals(home.path()), 0);
    // The header, the model and thinking level it started with, and the turn.
    assert_eq!(saved(home.path()).len(), 5);
}

/// L1-5. A new chat records the model and the thinking level it was started
/// with, once, before its first message, as the released app does
/// (`agent_session_services.py:606-621`). Opening it again with the same
/// settings adds neither again.
#[test]
fn a_new_chat_records_its_model_and_thinking_level_once() {
    let home = tempfile::tempdir().unwrap();
    let kinds = |rows: &[Value]| -> Vec<String> {
        rows.iter()
            .map(|r| match r["type"].as_str().unwrap() {
                "message" => r["message"]["role"].as_str().unwrap().to_owned(),
                other => other.to_owned(),
            })
            .collect()
    };
    let mut args = CHAT.to_vec();
    args.push("hello");
    for round in 1..=2 {
        let (port, job) = serve(vec![chat_text("ok")]);
        assert!(run(home.path(), port, &args).status.success());
        job.join().unwrap();
        let rows = saved(home.path());
        let mut expected = vec!["session", "model_change", "thinking_level_change"];
        expected.extend(["user", "assistant"].repeat(round));
        assert_eq!(kinds(&rows), expected, "round {round}");
        assert_eq!(rows[1]["provider"], "groq-loopback");
        assert_eq!(rows[1]["modelId"], "llama-3.1-8b-instant");
        assert_eq!(rows[2]["thinkingLevel"], "off");
    }
}

/// L1-5. A chat file that is already there is not a new chat, even when it
/// holds only its header: it gets the thinking level, once, and no model row
/// (`agent_session_services.py:571-575` calls a chat fresh only when its file
/// is missing or empty; `:616-621`).
#[test]
fn a_chat_that_holds_only_its_header_is_not_a_new_chat() {
    let home = tempfile::tempdir().unwrap();
    let header = json!({"type":"session","version":3,"id":"hand","cwd":home.path(),
        "timestamp":"2026-12-18T00:00:00.000Z"});
    std::fs::write(home.path().join("chat.jsonl"), format!("{header}\n")).unwrap();
    let mut args = CHAT.to_vec();
    args.push("hello");
    for round in 1..=2 {
        let (port, job) = serve(vec![chat_text("ok")]);
        assert!(run(home.path(), port, &args).status.success());
        job.join().unwrap();
        let rows = saved(home.path());
        let kinds: Vec<&str> = rows.iter().map(|r| r["type"].as_str().unwrap()).collect();
        let mut expected = vec!["session", "thinking_level_change"];
        expected.extend(["message"].repeat(2 * round));
        assert_eq!(kinds, expected, "round {round}");
        assert_eq!(rows[1]["thinkingLevel"], "off");
    }
}

/// Answer one request with HTTP 400 and `body`.
fn refuse(body: String) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let job = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap().to_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        socket.read_exact(&mut vec![0; length]).unwrap();
        write!(
            socket,
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    (port, job)
}
/// WP-R1 B1. Output and the saved chat hold what was said, exactly, so what
/// must not be shown is masked where it enters: a provider's error text that
/// echoes a credential is masked in the provider transport (WP5b), and is
/// therefore masked on every output and in the chat file.
#[test]
fn a_credential_echoed_in_a_provider_error_is_masked_everywhere() {
    // A credential the text names as one, and the key this client is
    // configured with (`OpenAi::loopback`), echoed bare with nothing that
    // marks it as a credential.
    let echoed = [
        ("abc123-echoed-credential", "rejected Authorization: Bearer abc123-echoed-credential"),
        ("dummy-test", "the value dummy-test is not accepted here"),
    ];
    let modes = ["print", "json", "rpc"];
    for (mode, (key, message)) in modes.iter().flat_map(|m| echoed.map(|e| (*m, e))) {
        let body = json!({"error":{"message":message}});
        let home = tempfile::tempdir().unwrap();
        let (port, job) = refuse(body.to_string());
        let mut args = CHAT.to_vec();
        let out = if mode == "rpc" {
            args.extend(["--mode", "rpc"]);
            let mut child = command(home.path(), port, &args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let request = json!({"id":1,"method":"prompt","params":{"text":"hello"}});
            writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
            child.wait_with_output().unwrap()
        } else {
            args.extend(["--mode", mode, "hello"]);
            run(home.path(), port, &args)
        };
        job.join().unwrap();
        let chat = std::fs::read_to_string(home.path().join("chat.jsonl")).unwrap();
        let shown = [
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            chat.clone(),
        ];
        for text in &shown {
            assert!(!text.contains(key), "{mode} {key}: {text}");
        }
        // The refusal itself is saved and shown, with the credential masked.
        assert!(chat.contains("[REDACTED]"), "{mode} {key}: {chat}");
        assert!(shown[..2].concat().contains("[REDACTED]"), "{mode} {key}: {shown:?}");
    }
}

/// Every string in a JSON value.
fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}
/// Run one prompt in RPC mode and return what the program wrote.
fn rpc_prompt(home: &Path, port: u16, text: &str) -> Output {
    let mut args = CHAT.to_vec();
    args.extend(["--mode", "rpc"]);
    let mut child = command(home, port, &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"id":1,"method":"prompt","params":{"text":text}});
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    child.wait_with_output().unwrap()
}
/// Design acceptance 3. Text that looks like a credential to a pattern, such
/// as code, is the same bytes in the request, in the chat file and in print,
/// JSON and RPC output (`session_store.py:921-940`: messages are saved and
/// shown exactly). The screen is covered in `live_tools.rs`.
#[test]
fn code_like_text_is_the_same_bytes_in_the_chat_and_on_every_output() {
    const ASKED: &str = "explain def login(password: str) and api_key=abc123";
    const SAID: &str =
        "def login(password: str):\n    self.max_tokens = max_tokens  # token=abc, secret: x";
    for mode in ["print", "json", "rpc"] {
        let home = tempfile::tempdir().unwrap();
        let (port, job) = serve(vec![chat_text(SAID)]);
        let out = if mode == "rpc" {
            rpc_prompt(home.path(), port, ASKED)
        } else {
            let mut args = CHAT.to_vec();
            args.extend(["--mode", mode, ASKED]);
            run(home.path(), port, &args)
        };
        assert!(out.status.success(), "{mode}: {out:?}");
        let mut sent = vec![];
        strings(&job.join().unwrap()[0], &mut sent);
        assert!(sent.iter().any(|s| s == ASKED), "{mode}: {sent:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        if mode == "print" {
            assert_eq!(stdout, format!("{SAID}\n"));
        } else {
            let mut shown = vec![];
            for line in stdout.lines() {
                strings(&serde_json::from_str(line).unwrap(), &mut shown);
            }
            assert!(shown.iter().any(|s| s == SAID), "{mode}: {stdout}");
        }
        let mut kept = vec![];
        saved(home.path()).iter().for_each(|row| strings(row, &mut kept));
        assert!(kept.iter().any(|s| s == ASKED), "{mode}: {kept:?}");
        assert!(kept.iter().any(|s| s == SAID), "{mode}: {kept:?}");
        let chat = std::fs::read_to_string(home.path().join("chat.jsonl")).unwrap();
        assert!(!stdout.contains("[REDACTED]") && !chat.contains("[REDACTED]"), "{mode}");
    }
}

/// Design acceptance 4. Two calls in one answer, with IDs that a pattern
/// would take for credentials, reach an RPC client, the provider's next
/// request and the chat file each with its own ID, and each result names its
/// own call.
#[test]
fn two_parallel_calls_reach_rpc_with_their_own_ids() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(home.path().join("b.txt"), "beta\n").unwrap();
    let ids = ["functions.get_token:0", "functions.get_token:1"];
    let call = |index: usize, path: &str| {
        json!({"index":index,"id":ids[index],
            "function":{"name":"read","arguments":json!({"path":path}).to_string()}})
    };
    let calls = vec![json!({"choices":[{"delta":{"tool_calls":[call(0, "a.txt"), call(1, "b.txt")]},
        "finish_reason":"tool_calls"}]})];
    let (port, job) = serve(vec![calls, chat_text("done")]);
    let out = rpc_prompt(home.path(), port, "read both");
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let frames: Vec<Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let events: Vec<&Value> = frames.iter().map(|f| &f["event"]).filter(|e| e.is_object()).collect();
    for kind in ["tool_execution_start", "tool_execution_end"] {
        let of_kind = events.iter().filter(|e| e["type"] == kind);
        let mut seen: Vec<&str> = of_kind.map(|e| e["toolCallId"].as_str().unwrap()).collect();
        seen.sort();
        assert_eq!(seen, ids, "{kind}: {stdout}");
    }
    // Each result names its call and holds that call's file.
    let results = events
        .iter()
        .filter(|e| e["type"] == "message_end" && e["message"]["role"] == "toolResult");
    let mut named: Vec<(String, bool)> = results
        .map(|e| {
            let id = e["message"]["toolCallId"].as_str().unwrap().to_owned();
            let text = e["message"]["content"].to_string();
            let own = if id == ids[0] { "alpha" } else { "beta" };
            (id, text.contains(own))
        })
        .collect();
    named.sort();
    assert_eq!(named, [(ids[0].to_owned(), true), (ids[1].to_owned(), true)], "{stdout}");
    // The provider is sent the results under the same IDs.
    let bodies = job.join().unwrap();
    let messages = bodies[1]["messages"].as_array().unwrap();
    let tools = messages.iter().filter(|m| m["role"] == "tool");
    let sent: Vec<&str> = tools.map(|m| m["tool_call_id"].as_str().unwrap()).collect();
    assert_eq!(sent, ids, "{}", bodies[1]);
    // And so does the chat file.
    let rows = saved(home.path());
    let results = rows.iter().filter(|r| r["message"]["role"] == "toolResult");
    let kept: Vec<&str> = results.map(|r| r["message"]["toolCallId"].as_str().unwrap()).collect();
    assert_eq!(kept, ids);
}

/// One RPC session whose requests are sent only after the previous reply.
struct Rpc(
    std::process::Child,
    std::io::BufReader<std::process::ChildStdout>,
);
impl Rpc {
    fn start(home: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
            .args([
                "--offline",
                "--tools",
                "echo",
                "--mode",
                "rpc",
                "--session",
                "s/chat.jsonl",
            ])
            .env_clear()
            .env("HOME", home)
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        Self(child, out)
    }
    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        use std::io::BufRead;
        let request = json!({"id":id,"method":method,"params":params});
        writeln!(self.0.stdin.as_mut().unwrap(), "{request}").unwrap();
        loop {
            let mut line = String::new();
            assert!(self.1.read_line(&mut line).unwrap() > 0, "closed early");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id && reply.get("event").is_none() {
                return reply;
            }
        }
    }
    fn close(mut self) {
        drop(self.0.stdin.take());
        assert!(self.0.wait().unwrap().success());
    }
}
#[cfg(unix)]
#[test]
fn failed_publication_keeps_turn_order() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("s");
    let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
    let mut rpc = Rpc::start(home.path());
    rpc.call(1, "get_state", json!({}));
    mode(0o500);
    let failed = rpc.call(2, "prompt", json!({"text":"one"}));
    mode(0o700);
    assert!(
        failed.get("error").is_some_and(|e| !e.is_null()),
        "{failed}"
    );
    rpc.call(3, "prompt", json!({"text":"two"}));
    rpc.close();
    let texts: Vec<_> = saved(&dir)
        .iter()
        .filter(|r| r["type"] == "message")
        .map(|r| r["message"]["content"].to_string())
        .collect();
    let expected = ["one", "one", "two", "two"];
    assert_eq!(texts.len(), expected.len(), "{texts:?}");
    for (text, want) in texts.iter().zip(expected) {
        assert!(text.contains(want), "{texts:?}");
    }
    assert_eq!(journals(&dir), 0);
}
#[test]
fn temporary_provider_failure_is_retried_and_reported() {
    let home = tempfile::tempdir().unwrap();
    // No frames means HTTP 429.
    let (port, job) = serve(vec![vec![], chat_text("recovered")]);
    let mut args = CHAT.to_vec();
    args.extend(["--mode", "rpc"]);
    let mut child = command(home.path(), port, &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"id":1,"method":"prompt","params":{"text":"hello"}});
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].clone())
        .collect();
    let start = events
        .iter()
        .find(|e| e["type"] == "auto_retry_start")
        .unwrap_or_else(|| panic!("{events:?}"));
    assert_eq!(start["maxAttempts"], 3);
    assert_eq!(start["delayMs"], 2000);
    let bodies = job.join().unwrap();
    assert_eq!(bodies[0]["messages"], bodies[1]["messages"]);
    let rows = saved(home.path());
    let last = &rows.last().unwrap()["message"];
    assert!(last.to_string().contains("recovered"), "{rows:?}");
}
#[test]
fn print_mode_says_why_a_turn_failed() {
    let home = tempfile::tempdir().unwrap();
    let (port, job) = serve(vec![vec![json!({"error":{"message":"private detail"}})]]);
    let mut args = CHAT.to_vec();
    args.push("hello");
    let out = run(home.path(), port, &args);
    job.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let shown = String::from_utf8(out.stderr).unwrap();
    assert!(shown.starts_with("Error: "), "{shown:?}");
    assert!(!shown.contains("private detail"));
}
#[test]
fn rejected_request_does_not_leave_a_journal() {
    let home = tempfile::tempdir().unwrap();
    let mut rpc = Rpc::start(home.path());
    rpc.call(1, "prompt", json!({"text":"one"}));
    rpc.call(2, "continue", json!({}));
    rpc.close();
    assert_eq!(journals(&home.path().join("s")), 0);
}
#[test]
fn openai_resumes_a_session_that_used_tools() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("note.txt"), "tulip\n").unwrap();
    let (port, job) = serve(vec![
        chat_call("read", json!({"path":"note.txt"})),
        chat_text("done"),
    ]);
    let mut args = CHAT.to_vec();
    args.push("hello");
    assert!(run(home.path(), port, &args).status.success());
    job.join().unwrap();
    let (port, job) = serve(vec![vec![
        json!({"type":"response.output_text.delta","delta":"again"}),
        json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"again"}]}]}}),
    ]]);
    let out = run(
        home.path(),
        port,
        &[
            "--provider",
            "openai-loopback",
            "--model",
            "gpt-5.4",
            "--approve",
            "--session",
            "chat.jsonl",
            "next",
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "again",
        "{out:?}"
    );
    assert!(job.join().unwrap()[0].to_string().contains("tulip"));
}
/// Gemini may omit call IDs, so each response must not restart them.
#[test]
fn google_completes_two_tool_rounds() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("note.txt"), "tulip\n").unwrap();
    let call = || {
        vec![
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"note.txt"}}}]},"finishReason":"STOP"}]}),
        ]
    };
    let (port, job) = serve(vec![
        call(),
        call(),
        vec![json!({"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}]})],
    ]);
    let out = run(
        home.path(),
        port,
        &[
            "--provider",
            "google-loopback",
            "--model",
            "gemini-2.5-flash",
            "--approve",
            "--tools",
            "read",
            "--no-session",
            "hello",
        ],
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "done",
        "{out:?}"
    );
    let last = job.join().unwrap().pop().unwrap().to_string();
    assert_eq!(last.matches("tulip").count(), 2, "{last}");
}

#[test]
fn thinking_is_validated_before_the_chat_starts() {
    for (first, last, expected) in [
        ("high", "bogus", "off"),
        ("medium", "OFF", "off"),
        ("bogus", "xhigh", "xhigh"),
        ("bogus", "max", "max"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let (port, job) = serve(vec![chat_text("ok")]);
        let mut args = CHAT.to_vec();
        args.extend(["--thinking", first, "--thinking", last, "hello"]);
        let out = run(home.path(), port, &args);
        assert!(out.status.success());
        job.join().unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        let warnings: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("Warning: Invalid thinking level"))
            .collect();
        if expected == last {
            assert!(warnings.is_empty());
        } else {
            assert_eq!(warnings, [format!(
                "Warning: Invalid thinking level \"{last}\". Valid values: off, minimal, low, medium, high, xhigh, max"
            )]);
        }
        assert_eq!(saved(home.path())[2]["thinkingLevel"], expected);
    }
}
