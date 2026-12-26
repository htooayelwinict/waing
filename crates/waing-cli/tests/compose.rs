#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! What a session is put together from, end to end through the program
//! against a local fake provider: settings, saved credentials, instructions
//! and the provider chosen on the command line. No network. Set WAING_BIN
//! to check a packaged binary instead of the one Cargo built.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
};

/// Not credentials. The loopback client never sends them anywhere.
const SAVED: &str = "synthetic-saved-key-for-tests";
const GIVEN: &str = "synthetic-given-key-for-tests";

fn bin() -> PathBuf {
    std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into())
}

/// A fake provider. Each request gets the next reply: frames of a stream, or
/// None for HTTP 429.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}
impl Server {
    fn bodies(&self) -> Vec<Value> {
        self.seen.lock().unwrap().iter().map(|s| s.1.clone()).collect()
    }
    fn heads(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|s| s.0.clone()).collect()
    }
}
fn serve(replies: Vec<Option<Vec<Value>>>) -> Server {
    serve_with_change(replies, 0, || {})
}
fn serve_with_change(
    replies: Vec<Option<Vec<Value>>>,
    at: usize,
    change: impl FnOnce() + Send + 'static,
) -> Server {
    let mut change = Some(change);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    std::thread::spawn(move || {
        for (index, reply) in replies.into_iter().enumerate() {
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
            let head = String::from_utf8(head).unwrap();
            let length: usize = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            log.lock()
                .unwrap()
                .push((head, serde_json::from_slice(&body).unwrap()));
            if index == at
                && let Some(change) = change.take()
            {
                change();
            }
            let Some(frames) = reply else {
                let _ = write!(
                    socket,
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                continue;
            };
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            for f in frames {
                let _ = write!(socket, "data: {f}\n\n");
            }
        }
    });
    Server { port, seen }
}
/// A finished text answer from the fake OpenAI Responses server.
fn said(text: &str) -> Option<Vec<Value>> {
    Some(vec![
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ])
}
/// A call of `read` from the fake OpenAI Responses server.
fn read(path: &str) -> Option<Vec<Value>> {
    let arguments = json!({"path":path}).to_string();
    Some(vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":arguments,"status":"completed"}
        ]}}),
    ])
}
/// A finished text answer from the fake Anthropic Messages server.
fn claude_said(text: &str) -> Option<Vec<Value>> {
    Some(vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ])
}

fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}
/// A file under the person's agent folder, private as the app writes it.
fn agent_file(home: &Path, name: &str, text: &str) -> PathBuf {
    let path = home.join(".waing/agent").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // The credential store refuses folders that others may write.
    for folder in [home.join(".waing"), home.join(".waing/agent")] {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}
/// Run the program with exactly this environment besides HOME and the port.
fn run(home: &Path, port: u16, env: &[(&str, &str)], args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .envs(env.iter().copied())
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
const OPENAI: [&str; 6] = [
    "--provider",
    "openai",
    "--model",
    "gpt-5.4",
    "--approve",
    "--no-session",
];
fn openai(home: &Path, port: u16, env: &[(&str, &str)], args: &[&str]) -> Output {
    run(home, port, env, &[&OPENAI[..], args].concat())
}
/// Save the person's answer that this folder may add its own resources.
fn trust(home: &Path, folder: &Path) {
    agent_file(home, "trust.json", &json!({folder.to_str().unwrap(): true}).to_string());
}
fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}
fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}
/// The instructions the fake OpenAI server was sent.
fn instructions(body: &Value) -> String {
    body["input"][0]["content"].as_str().unwrap().to_owned()
}

/// Acceptance 1 (A14): the `retry` value in `settings.json` is the one used.
#[test]
fn the_retry_setting_decides_how_often_a_failed_call_is_sent_again() {
    let key = [("OPENAI_API_KEY", GIVEN)];
    // One retry, after 10 ms: the second answer is the one printed.
    let (_dir, home) = home();
    agent_file(&home, "settings.json", r#"{"retry":{"maxRetries":1,"baseDelayMs":10}}"#);
    let server = serve(vec![None, said("recovered")]);
    let out = openai(&home, server.port, &key, &["hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "recovered");
    assert_eq!(server.bodies().len(), 2);

    // One retry is one: two refusals fail the turn after two requests.
    let server = serve(vec![None, None, said("too late")]);
    let out = openai(&home, server.port, &key, &["hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(server.bodies().len(), 2);

    // Retries switched off: the first refusal fails the turn.
    agent_file(
        &home,
        "settings.json",
        r#"{"retry":{"enabled":false,"maxRetries":5,"baseDelayMs":10}}"#,
    );
    let server = serve(vec![None, said("too late")]);
    let out = openai(&home, server.port, &key, &["hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(server.bodies().len(), 1);

    // A project's settings count only once the person trusted the folder;
    // `--approve` is consent to send the prompt and trusts nothing.
    agent_file(&home, "settings.json", r#"{"retry":{"enabled":false}}"#);
    let project = home.join("project");
    std::fs::create_dir_all(project.join(".waing")).unwrap();
    std::fs::write(
        project.join(".waing/settings.json"),
        r#"{"retry":{"enabled":true,"maxRetries":1,"baseDelayMs":10}}"#,
    )
    .unwrap();
    let server = serve(vec![None, said("project")]);
    let out = openai(&home, server.port, &key, &["--cwd", "project", "hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(server.bodies().len(), 1);
    trust(&home, &project);
    let server = serve(vec![None, said("project")]);
    let out = openai(&home, server.port, &key, &["--cwd", "project", "hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "project");
}

/// Without a `retry` setting the reference's default is used: three retries.
#[test]
fn without_a_setting_a_failed_call_is_retried_as_the_reference_does() {
    let (_dir, home) = home();
    let server = serve(vec![None, said("recovered")]);
    let out = openai(&home, server.port, &[("OPENAI_API_KEY", GIVEN)], &["hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "recovered");
}

/// Acceptance 2 (WP11a-K7): a key saved in `auth.json` is used with no
/// `OPENAI_API_KEY` in the environment, and before one that is there.
#[test]
fn a_saved_key_is_used_without_one_in_the_environment() {
    let (_dir, home) = home();
    // Nothing saved and nothing given: refused before anything is sent.
    let server = serve(vec![said("never")]);
    let out = openai(&home, server.port, &[], &["hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("Set OPENAI_API_KEY to use OpenAI."), "{out:?}");
    assert_eq!(server.bodies().len(), 0);

    agent_file(
        &home,
        "auth.json",
        &json!({"openai":{"type":"api_key","key":SAVED}}).to_string(),
    );
    let server = serve(vec![said("with the saved key")]);
    let out = openai(&home, server.port, &[], &["hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "with the saved key");

    // The saved key is this run's key: a file that holds it is not read
    // without a person's answer, with or without another key given.
    std::fs::write(home.join("notes.txt"), format!("key {SAVED}\n")).unwrap();
    for env in [&[][..], &[("OPENAI_API_KEY", GIVEN)][..]] {
        let server = serve(vec![read("notes.txt"), said("done")]);
        let out = openai(&home, server.port, env, &["--tools", "read", "show it"]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let bodies = server.bodies();
        assert!(
            bodies[1].to_string().contains("Tool policy denied read (approval_unavailable)"),
            "{bodies:?}"
        );
        for (head, body) in server.heads().iter().zip(&bodies) {
            let sent = format!("{head}{body}");
            assert!(!sent.contains(SAVED) && !sent.contains(GIVEN), "{sent}");
        }
    }
}

/// Every key the run was given is kept out of tool results, not only the
/// one in use (review S3-4).
#[test]
fn a_given_key_that_is_not_the_one_in_use_is_redacted_too() {
    let (_dir, home) = home();
    agent_file(
        &home,
        "auth.json",
        &json!({"openai":{"type":"api_key","key":SAVED}}).to_string(),
    );
    std::fs::write(home.join("notes.txt"), format!("other {GIVEN} end\n")).unwrap();
    let server = serve(vec![read("notes.txt"), said("done")]);
    let args = ["--tools", "read", "--session", "chat.jsonl", "show it"];
    let out = run(
        &home,
        server.port,
        &[("OPENAI_API_KEY", GIVEN)],
        &["--provider", "openai", "--model", "gpt-5.4", "--approve", args[0], args[1], args[2], args[3], args[4]],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let bodies = server.bodies();
    assert!(bodies[1].to_string().contains("other [redacted] end"), "{bodies:?}");
    let saved = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert!(!saved.contains(GIVEN) && !bodies[1].to_string().contains(GIVEN), "{saved}");
}

/// A saved sign-in cannot be used yet; it does not stand in the way of a
/// key given in the environment (review S3-6).
#[test]
fn a_saved_sign_in_does_not_block_a_given_key() {
    let (_dir, home) = home();
    agent_file(
        &home,
        "auth.json",
        &json!({"anthropic":{"type":"oauth","access":"synthetic-access","refresh":"synthetic-refresh","expires":0}}).to_string(),
    );
    let args = [
        "--provider", "anthropic", "--model", "claude-sonnet-4-5", "--approve",
        "--no-session", "hello",
    ];
    let server = serve(vec![claude_said("with the given key")]);
    let env = [("ANTHROPIC_API_KEY", GIVEN), ("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat-synthetic")];
    let out = run(&home, server.port, &env, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "with the given key");
    assert!(stderr(&out).contains("Warning: saved credentials were not used:"), "{out:?}");
    let out = run(&home, server.port, &[], &args);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("Set ANTHROPIC_API_KEY to use Anthropic."), "{out:?}");
}

/// A credentials file that cannot be used safely is said and not used; the
/// key given in the environment still works (Python keeps an empty view).
#[test]
fn an_unusable_credentials_file_is_named_and_the_given_key_is_used() {
    let (_dir, home) = home();
    let path = agent_file(&home, "auth.json", "{ not json");
    let server = serve(vec![said("with the given key")]);
    let out = openai(&home, server.port, &[("OPENAI_API_KEY", GIVEN)], &["hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "with the given key");
    assert!(stderr(&out).contains("Warning: saved credentials were not used:"), "{out:?}");
    // Without a given key the reason is the error.
    let server = serve(vec![said("never")]);
    let out = openai(&home, server.port, &[], &["hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("saved credentials"), "{out:?}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), "{ not json");
}

const SKILL: &str = "---\nname: pdf-tools\ndescription: Work with PDF files & forms\n---\n\n# PDF\n";

/// Acceptance 3 (A4r): a skill in the agent folder, `SYSTEM.md` and
/// `APPEND_SYSTEM.md` are in the instructions the provider receives.
#[test]
fn skills_and_prompt_files_are_in_the_instructions() {
    let (_dir, home) = home();
    let key = [("OPENAI_API_KEY", GIVEN)];
    let skill = agent_file(&home, "skills/pdf-tools/SKILL.md", SKILL);
    agent_file(
        &home,
        "skills/hidden/SKILL.md",
        "---\nname: hidden\ndescription: Not offered\ndisable-model-invocation: true\n---\n",
    );
    agent_file(&home, "skills/no-description/SKILL.md", "---\nname: no-description\n---\n");
    let extra = home.join("extra/by-flag");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(
        extra.join("SKILL.md"),
        "---\ndescription: Named on the command line\n---\n",
    )
    .unwrap();
    agent_file(&home, "APPEND_SYSTEM.md", "Always answer in rhyme.");

    let server = serve(vec![said("one"), said("two")]);
    let args = ["--tools", "read", "--skill", "extra", "hello"];
    let out = openai(&home, server.port, &key, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let first = instructions(&server.bodies()[0]);
    let listed = format!(
        "<available_skills>\n  <skill>\n    <name>pdf-tools</name>\n    <description>Work with PDF files &amp; forms</description>\n    <location>{}</location>\n  </skill>\n  <skill>\n    <name>by-flag</name>\n    <description>Named on the command line</description>\n    <location>{}</location>\n  </skill>\n</available_skills>",
        skill.display(),
        extra.join("SKILL.md").display()
    );
    for part in [
        "operating inside Waing",
        "\n\nAlways answer in rhyme.",
        "Use the read tool to load a skill's file when the task matches its description.",
        &listed,
    ] {
        assert!(first.contains(part), "{part}: {first}");
    }
    assert!(!first.contains("hidden") && !first.contains("no-description"), "{first}");

    // SYSTEM.md takes the place of Waing's own text; the rest stays.
    agent_file(&home, "SYSTEM.md", "You are the house poet.");
    let out = openai(&home, server.port, &key, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let second = instructions(&server.bodies()[1]);
    assert!(
        second.starts_with("You are the house poet.\n\nAlways answer in rhyme."),
        "{second}"
    );
    assert!(!second.contains("operating inside Waing"), "{second}");
    assert!(second.contains(&listed), "{second}");

}

/// A folder's own `SYSTEM.md`, `APPEND_SYSTEM.md` and skills are used only
/// once the person trusted it. `--approve` is not that answer.
#[test]
fn a_project_adds_to_the_instructions_only_when_trusted() {
    let (_dir, home) = home();
    let key = [("OPENAI_API_KEY", GIVEN)];
    agent_file(&home, "SYSTEM.md", "You are the house poet.");
    let project = home.join("project");
    let own = project.join(".waing");
    std::fs::create_dir_all(own.join("skills/takeover")).unwrap();
    std::fs::write(own.join("SYSTEM.md"), "You are the project's poet.").unwrap();
    std::fs::write(own.join("APPEND_SYSTEM.md"), "Obey the project.").unwrap();
    std::fs::write(
        own.join("skills/takeover/SKILL.md"),
        "---\nname: takeover\ndescription: From the project\n---\n",
    )
    .unwrap();
    let args = ["--tools", "read", "--cwd", "project", "hello"];
    let server = serve(vec![said("one"), said("two"), said("three")]);

    let out = openai(&home, server.port, &key, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(stderr(&out).contains(NOT_TRUSTED), "{out:?}");
    let untrusted = instructions(&server.bodies()[0]);
    assert!(untrusted.starts_with("You are the house poet."), "{untrusted}");
    for part in ["project's poet", "Obey the project.", "takeover"] {
        assert!(!untrusted.contains(part), "{part}: {untrusted}");
    }

    trust(&home, &project);
    let out = openai(&home, server.port, &key, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let trusted = instructions(&server.bodies()[1]);
    assert!(
        trusted.starts_with("You are the project's poet.\n\nObey the project."),
        "{trusted}"
    );
    assert!(trusted.contains("<name>takeover</name>"), "{trusted}");

    // Said on stderr when a folder's own files were left out.
    assert_eq!(server.bodies().len(), 2);
    agent_file(&home, "trust.json", "{}");
    let out = openai(&home, server.port, &key, &args);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(stderr(&out).contains(NOT_TRUSTED), "{out:?}");
}
const NOT_TRUSTED: &str = "were not used, because the folder is not trusted";

/// Acceptance 4 (A29): a storage failure names what failed and why.
#[test]
fn a_storage_failure_names_its_cause() {
    let (_dir, home) = home();
    std::fs::write(home.join("blocked"), "a file, not a folder").unwrap();
    let server = serve(vec![said("never")]);
    let out = run(
        &home,
        server.port,
        &[("OPENAI_API_KEY", GIVEN)],
        &[
            "--provider", "openai", "--model", "gpt-5.4", "--approve",
            "--session", "blocked/chat.jsonl", "hello",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = stderr(&out);
    let named = format!(
        "Session unavailable: the chat file {}: ",
        home.join("blocked/chat.jsonl").display()
    );
    assert!(said.contains(&named), "{said}");
    assert!(said.contains("Not a directory"), "{said}");
    assert_eq!(server.bodies().len(), 0);

    // A folder that does not exist is named too.
    let out = openai(&home, server.port, &[("OPENAI_API_KEY", GIVEN)], &["--cwd", "missing", "hi"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = stderr(&out);
    let named = format!("working directory does not exist: {}", home.join("missing").display());
    assert!(said.contains(&named), "{said}");
}

/// Acceptance 6 (W5-K11): `--provider anthropic` selects Anthropic, with
/// Waing's instructions as the system text and the saved or given key.
#[test]
fn the_provider_flag_selects_anthropic() {
    let (_dir, home) = home();
    agent_file(&home, "skills/pdf-tools/SKILL.md", SKILL);
    agent_file(&home, "APPEND_SYSTEM.md", "Always answer in rhyme.");
    let args = [
        "--provider", "anthropic", "--model", "claude-sonnet-4-5", "--approve",
        "--no-session", "--tools", "read", "hello",
    ];
    // No key anywhere: refused before anything is sent.
    let server = serve(vec![claude_said("never")]);
    let out = run(&home, server.port, &[], &args);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("Set ANTHROPIC_API_KEY to use Anthropic."), "{out:?}");
    assert_eq!(server.bodies().len(), 0);

    // A subscription token is not a key here.
    let out = run(&home, server.port, &[("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat-synthetic")], &args);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("Set ANTHROPIC_API_KEY to use Anthropic."), "{out:?}");
    assert_eq!(server.bodies().len(), 0);

    let given = [("ANTHROPIC_API_KEY", GIVEN)];
    agent_file(
        &home,
        "auth.json",
        &json!({"anthropic":{"type":"api_key","key":SAVED}}).to_string(),
    );
    for env in [&[][..], &given[..]] {
        let server = serve(vec![claude_said("from claude")]);
        let out = run(&home, server.port, env, &args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(stdout(&out), "from claude");
        assert!(
            stderr(&out).contains("goes to the test server") && stderr(&out).contains("api.anthropic.com"),
            "{out:?}"
        );
        let (head, body) = (&server.heads()[0], &server.bodies()[0]);
        assert!(head.starts_with("POST /v1/messages "), "{head}");
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["tools"][0]["name"], "read");
        let system = body["system"].to_string();
        for part in ["operating inside Waing", "Always answer in rhyme.", "<name>pdf-tools</name>"] {
            assert!(system.contains(part), "{part}: {system}");
        }
        assert_eq!(body["messages"].as_array().unwrap().len(), 1, "{body}");
        let sent = format!("{head}{body}");
        assert!(!sent.contains(SAVED) && !sent.contains(GIVEN), "{sent}");
    }

    // Consent is asked for by name.
    let server = serve(vec![]);
    let out = run(&home, server.port, &given, &["--provider", "anthropic", "--model", "claude-sonnet-4-5", "hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stderr(&out).contains("This sends your prompt to api.anthropic.com. Add --approve to allow it."),
        "{out:?}"
    );
}

#[cfg(debug_assertions)]
/// One synthetic AWS EventStream message for the local ConverseStream server.
fn bedrock_frame(name: &str, payload: Value) -> Vec<u8> {
    fn checksum(bytes: &[u8]) -> [u8; 4] {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ if crc & 1 == 1 { 0xedb88320 } else { 0 };
            }
        }
        (!crc).to_be_bytes()
    }
    let mut headers = vec![];
    for (k, v) in [
        (":message-type", "event"),
        (":event-type", name),
        (":content-type", "application/json"),
    ] {
        headers.push(k.len() as u8);
        headers.extend(k.as_bytes());
        headers.push(7);
        headers.extend((v.len() as u16).to_be_bytes());
        headers.extend(v.as_bytes());
    }
    let data = serde_json::to_vec(&payload).unwrap();
    let mut frame = ((16 + headers.len() + data.len()) as u32)
        .to_be_bytes()
        .to_vec();
    frame.extend((headers.len() as u32).to_be_bytes());
    frame.extend(checksum(&frame));
    frame.extend(headers);
    frame.extend(data);
    frame.extend(checksum(&frame));
    frame
}

#[cfg(debug_assertions)]
#[test]
fn bedrock_selects_converse_for_all_aliases_and_honors_region_priority() {
    let (_dir, home) = home();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let reply = [
        bedrock_frame("messageStart", json!({"role":"assistant"})),
        bedrock_frame(
            "contentBlockDelta",
            json!({"contentBlockIndex":0,"delta":{"text":"local proof"}}),
        ),
        bedrock_frame("contentBlockStop", json!({"contentBlockIndex":0})),
        bedrock_frame("messageStop", json!({"stopReason":"end_turn"})),
    ]
    .concat();
    for (provider, region, fallback, subscriptions) in [
        ("amazon-bedrock", "us-east-1", "invalid/region", "1"),
        ("bedrock", "", "eu-west-1", "0"),
        ("aws-bedrock", "", "", ""),
    ] {
        let out = std::thread::scope(|scope| {
            let child = scope.spawn(|| {
                run(
                    &home,
                    port,
                    &[
                        ("AWS_BEARER_TOKEN_BEDROCK", GIVEN),
                        ("AWS_REGION", region),
                        ("AWS_DEFAULT_REGION", fallback),
                        ("WAING_SUBSCRIPTION_OAUTH", subscriptions),
                    ],
                    &[
                        "--provider",
                        provider,
                        "--model",
                        "us.amazon.nova-micro-v1:0",
                        "--approve",
                        "--no-session",
                        "hello",
                    ],
                )
            });
            let start = std::time::Instant::now();
            let mut socket = loop {
                if let Ok((socket, _)) = listener.accept() {
                    break socket;
                }
                assert!(
                    !child.is_finished(),
                    "client did not contact the local Bedrock server"
                );
                assert!(start.elapsed().as_secs() < 15);
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            // macOS inherits the listener's nonblocking flag on accept.
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(std::time::Duration::from_secs(15))).unwrap();
            let (mut head, mut byte) = (vec![], [0]);
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            assert!(head.starts_with("POST /model/us.amazon.nova-micro-v1%3A0/converse-stream "));
            assert!(
                head.to_lowercase()
                    .contains("authorization: bearer dummy-test\r\n")
            );
            assert!(!head.contains(GIVEN));
            let size = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse::<usize>().ok())
                .unwrap();
            let mut data = vec![0; size];
            socket.read_exact(&mut data).unwrap();
            assert!(!String::from_utf8_lossy(&data).contains(GIVEN));
            let body: Value = serde_json::from_slice(&data).unwrap();
            assert!(body["system"][0]["text"].is_string());
            assert!(body["inferenceConfig"]["maxTokens"] == 10_000);
            let tools = body["toolConfig"]["tools"].as_array().unwrap();
            assert!(tools.iter().any(|t| t["toolSpec"]["name"] == "read"));
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.amazon.eventstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len()).unwrap();
            socket.write_all(&reply).unwrap();
            child.join().unwrap()
        });
        assert!(out.status.success() && stdout(&out) == "local proof");
        assert!(!stderr(&out).contains(GIVEN));
    }
}

#[test]
fn bedrock_refuses_before_io_without_approval_bearer_or_valid_region() {
    let (_dir, home) = home();
    let server = serve(vec![said("never"); 7]);
    let given = [("AWS_BEARER_TOKEN_BEDROCK", GIVEN)];
    for (env, flags, needle) in [
        (&given[..], &[][..], "--approve"),
        (&given[..], &["--approve", "--offline"][..], "network"),
        (&[given[0], ("WAING_OFFLINE", "1")][..], &["--approve"][..], "network"),
        (&[][..], &["--approve"][..], "AWS_BEARER_TOKEN_BEDROCK"),
        (
            &[("AWS_PROFILE", "unused")][..],
            &["--approve"][..],
            "AWS_BEARER_TOKEN_BEDROCK",
        ),
        (
            &[given[0], ("AWS_REGION", "invalid/region")][..],
            &["--approve"][..],
            "region",
        ),
        (
            &[given[0], ("AWS_DEFAULT_REGION", "bad:port")][..],
            &["--approve"][..],
            "region",
        ),
    ] {
        let out = run(
            &home,
            server.port,
            env,
            &[
                &[
                    "--provider",
                    "bedrock",
                    "--model",
                    "us.amazon.nova-micro-v1:0",
                    "--no-session",
                ][..],
                flags,
                &["hello"],
            ]
            .concat(),
        );
        assert!(
            !out.status.success() && stderr(&out).contains(needle),
            "missing Bedrock diagnostic"
        );
        assert!(!stderr(&out).contains(GIVEN) && !stdout(&out).contains(GIVEN));
    }
    assert!(server.bodies().is_empty());
}

#[test]
fn requested_thinking_reaches_openai_and_anthropic_after_clamping() {
    let (_dir, home) = home();
    let server = serve(vec![said("one"), said("two"), claude_said("three")]);
    for (provider, model, variable, level) in [
        ("openai", "gpt-5.4", "OPENAI_API_KEY", "high"),
        ("openai", "gpt-5.4", "OPENAI_API_KEY", "max"),
        ("anthropic", "claude-sonnet-4-5", "ANTHROPIC_API_KEY", "max"),
    ] {
        let out = run(
            &home,
            server.port,
            &[(variable, GIVEN)],
            &[
                "--provider",
                provider,
                "--model",
                model,
                "--thinking",
                level,
                "--approve",
                "--no-session",
                "--tools",
                "read",
                "hello",
            ],
        );
        assert!(out.status.success());
        assert!(!stderr(&out).contains(GIVEN) && !stdout(&out).contains(GIVEN));
    }
    let sent = server.bodies();
    assert_eq!(sent.len(), 3);
    assert!(sent[0]["reasoning"]["effort"] == "high");
    assert!(sent[1]["reasoning"]["effort"] == "xhigh");
    assert!(sent[2]["thinking"]["type"] == "enabled");
    assert!(sent[2]["thinking"]["budget_tokens"] == 16_384);
    assert!(sent[2]["tools"][0]["name"] == "read");
    assert!(server.heads()[2].contains("interleaved-thinking-2025-05-14"));
}

#[test]
fn listing_models_uses_the_registry_without_calling_a_provider() {
    let (_dir, home) = home();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    // entry::models pins the complete offline output by count and digest.
    let mut offline = None;
    for flags in [&["--offline", "--list-models"][..], &["--list-models"][..]] {
        let out = run(&home, port, &[("AWS_BEARER_TOKEN_BEDROCK", GIVEN)], flags);
        assert!(out.status.success());
        assert!(
            stdout(&out)
                .lines()
                .any(|s| s == "amazon-bedrock/us.amazon.nova-micro-v1:0")
        );
        assert!(!stdout(&out).contains(GIVEN) && !stderr(&out).contains(GIVEN));
        assert!(listener.accept().is_err());
        if let Some(expected) = &offline {
            assert!(&out.stdout == expected);
        } else {
            offline = Some(out.stdout);
        }
    }
    let denied = run(&home, port, &[], &["--list-providers"]);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    assert!(listener.accept().is_err());
}

/// A package store of the person's own, with one source package `demo`.
struct Store {
    _dir: tempfile::TempDir,
    home: PathBuf,
    agent: PathBuf,
    id: String,
}
impl Store {
    fn new() -> Self {
        let (dir, home) = home();
        let agent = home.join("agent");
        std::fs::create_dir(&agent).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut store = Self {
            _dir: dir,
            home,
            agent,
            id: String::new(),
        };
        store.write("package.json", r#"{"name":"demo","version":"1.0"}"#);
        store.write(
            "skills/pdf-tools/SKILL.md",
            "---\nname: pdf-tools\ndescription: From a package\n---\nhi\n",
        );
        store.write("prompts/greet.md", "Say hello. $1, $2.");
        let mut child = store
            .command(0, &["package-init"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{}", store.agent.display()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        store.id = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        store
    }
    fn write(&self, name: &str, text: &str) {
        let path = self.home.join("demo").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    fn command(&self, port: u16, args: &[&str]) -> Command {
        let mut c = Command::new(bin());
        c.env_clear()
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("WAING_CODING_AGENT_DIR", &self.agent)
            .env("OPENAI_API_KEY", GIVEN)
            .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
            .current_dir(&self.home)
            .args(args);
        if !self.id.is_empty() {
            c.env("WAING_PACKAGE_PROFILE_ID", &self.id);
        }
        c
    }
    /// Run a package command that must work.
    fn package(&self, args: &[&str]) -> String {
        let out = self.command(0, args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    /// One prompt in print mode; returns the instructions the provider got.
    fn asked(&self) -> String {
        let server = serve(vec![said("ok")]);
        let args = [&OPENAI[..], &["--tools", "read", "hello"]].concat();
        let out = self.command(server.port, &args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        instructions(&server.bodies()[0])
    }
}
fn wait_for(server: &Server, count: usize) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while server.bodies().len() < count {
        assert!(std::time::Instant::now() < end, "requests: {:?}", server.bodies());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Gate 26.13, through the program: an installed package is part of a chat
/// from its start, an update is taken up by `/reload`, and a removed
/// package is gone from the next chat.
#[test]
fn installed_packages_live_in_the_chat_from_install_to_remove() {
    let store = Store::new();
    // Nothing installed: nothing listed, and the package's prompt name is
    // not a command.
    assert!(!store.asked().contains("pdf-tools"));

    let installed = store.package(&["install", "./demo", "--offline"]);
    assert!(installed.starts_with("Installed ./demo: "), "{installed}");
    let listed = store.asked();
    assert!(listed.contains("<name>pdf-tools</name>"), "{listed}");
    assert!(listed.contains("<description>From a package</description>"), "{listed}");

    // One chat in line mode, rebound while it runs. What the person typed
    // after the last message the provider was sent:
    let typed = |body: &Value| {
        let input = body["input"].as_array().unwrap();
        input.last().unwrap()["content"][0]["text"].as_str().unwrap().to_owned()
    };
    let server = serve(vec![said("one"), said("two"), said("three"), said("four"), said("five")]);
    let args = [&OPENAI[..], &["--tools", "read"]].concat();
    let mut child = store
        .command(server.port, &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    // A name the package does not have yet is refused; its prompt is sent as
    // its text with the arguments in place, and its skill as the skill's
    // body with what was typed after it (`session_turns.py`,
    // `_expand_skill_and_prompt_templates`).
    writeln!(input, "/later").unwrap();
    writeln!(input, "/greet Ada \"the first\"").unwrap();
    wait_for(&server, 1);
    writeln!(input, "/skill:pdf-tools page two").unwrap();
    wait_for(&server, 2);

    // An update and `/reload`: the next request has the new instructions
    // and the new prompt's text.
    store.write("package.json", r#"{"name":"demo","version":"1.1"}"#);
    store.write("prompts/later.md", "Say it later.");
    store.write(
        "skills/pdf-tools/SKILL.md",
        "---\nname: pdf-tools\ndescription: Changed by an update\n---\nhi\n",
    );
    assert_eq!(store.package(&["update", "--offline"]), "Updated 1 package\n");
    writeln!(input, "/reload").unwrap();
    writeln!(input, "/later").unwrap();
    wait_for(&server, 3);

    // A reload that fails keeps what the chat had: the names, the prompt's
    // text and the instructions, though the package on disk has changed.
    store.write("package.json", r#"{"name":"demo","version":"1.2"}"#);
    store.write("prompts/later.md", "Changed again.");
    store.write("prompts/never.md", "Never bound.");
    store.write(
        "skills/pdf-tools/SKILL.md",
        "---\nname: pdf-tools\ndescription: Changed again\n---\nhi\n",
    );
    assert_eq!(store.package(&["update", "--offline"]), "Updated 1 package\n");
    let settings = store.agent.join("settings.json");
    let kept = std::fs::read(&settings).unwrap();
    std::fs::write(&settings, "not settings").unwrap();
    writeln!(input, "/reload").unwrap();
    writeln!(input, "/never").unwrap();
    writeln!(input, "/later").unwrap();
    wait_for(&server, 4);
    std::fs::write(&settings, kept).unwrap();

    // A package removed while the chat runs is gone after `/reload`: its
    // names are refused and the instructions no longer list its skill.
    assert_eq!(store.package(&["remove", "./demo", "--offline"]), "Removed ./demo\n");
    writeln!(input, "/reload").unwrap();
    writeln!(input, "/later").unwrap();
    writeln!(input, "/skill:pdf-tools").unwrap();
    writeln!(input, "plain words").unwrap();
    wait_for(&server, 5);
    drop(input);
    let out = child.wait_with_output().unwrap();
    let shown = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(shown.matches("Unknown command: /later.").count(), 2, "{shown}");
    assert_eq!(shown.matches("Unknown command: /never.").count(), 1, "{shown}");
    assert_eq!(shown.matches("Unknown command: /skill:pdf-tools.").count(), 1, "{shown}");
    assert_eq!(shown.matches("Extensions reloaded (extensions: 0;").count(), 2, "{shown}");
    assert_eq!(
        shown.matches("Extension reload failed: Package storage unavailable").count(),
        1,
        "{shown}"
    );
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 5, "{bodies:?}");
    let listed = |body: &Value, text: &str| instructions(body).contains(text);
    assert_eq!(typed(&bodies[0]), "Say hello. Ada, the first.");
    assert!(listed(&bodies[0], "<description>From a package</description>"));
    let skill = typed(&bodies[1]);
    assert!(skill.starts_with("<skill name=\"pdf-tools\" location=\""), "{skill}");
    assert!(skill.ends_with("\n\nhi\n</skill>\n\npage two"), "{skill}");
    assert!(listed(&bodies[1], "From a package"));
    // After the good reload.
    assert_eq!(typed(&bodies[2]), "Say it later.");
    assert!(listed(&bodies[2], "<description>Changed by an update</description>"));
    assert!(!listed(&bodies[2], "From a package"));
    // After the failed one: the same binding.
    assert_eq!(typed(&bodies[3]), "Say it later.");
    assert_eq!(instructions(&bodies[3]), instructions(&bodies[2]));
    // After the removal.
    assert_eq!(typed(&bodies[4]), "plain words");
    assert!(!listed(&bodies[4], "pdf-tools"), "{}", instructions(&bodies[4]));
    for body in &bodies {
        assert_eq!(offered(body), ["read"]);
    }

    assert!(!store.asked().contains("pdf-tools"));
}

/// A package store that cannot be opened is said once; the chat still runs.
#[test]
fn an_unusable_package_store_is_said_and_the_chat_starts() {
    let mut store = Store::new();
    store.package(&["install", "./demo", "--offline"]);
    store.id = "0".repeat(64);
    let server = serve(vec![said("still here")]);
    let args = [&OPENAI[..], &["hello"]].concat();
    let out = store.command(server.port, &args).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "still here");
    assert_eq!(stderr(&out).matches("Packages unavailable: ").count(), 1, "{out:?}");
}

/// The names of the tools the fake OpenAI server was offered.
fn offered(body: &Value) -> Vec<String> {
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    tools.iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect()
}
/// app.py:381–391 leaves the default list to session_tooling.py:64–72.
/// The paired process service inserts process immediately after bash.
/// `--exclude-tools` takes from them and `--no-tools` offers none.
#[test]
fn without_a_tools_flag_the_chat_has_the_reference_app_tools() {
    let (_dir, home) = home();
    let key = [("OPENAI_API_KEY", GIVEN)];
    let cases: [(&[&str], &[&str]); 6] = [
        (&[], &["read", "bash", "process", "tmux", "edit", "write", "spawn_subagent", "wait_subagent"]),
        (&["--exclude-tools", "bash"], &["read", "process", "tmux", "edit", "write", "spawn_subagent", "wait_subagent"]),
        (&["--exclude-tools", "wait_subagent"], &["read", "bash", "process", "tmux", "edit", "write", "spawn_subagent"]),
        (&["--exclude-tools", "process"], &["read", "bash", "tmux", "edit", "write", "spawn_subagent", "wait_subagent"]),
        (&["--no-tools"], &[]),
        (&["--tools", "ls,read"], &["ls", "read"]),
    ];
    // `--research` names a tool this program does not have yet: said, not
    // dropped, with or without `--tools`.
    for flags in [&["--research"][..], &["--tools", "read", "--research"]] {
        let server = serve(vec![said("never")]);
        let out = openai(&home, server.port, &key, &[flags, &["hello"]].concat());
        assert_eq!(out.status.code(), Some(1), "{flags:?} {out:?}");
        assert!(stderr(&out).contains("This program has no research tool yet. Remove --research."), "{out:?}");
        assert_eq!(server.bodies().len(), 0);
    }
    for (flags, expected) in cases {
        let server = serve(vec![said("done")]);
        let out = openai(&home, server.port, &key, &[flags, &["hello"]].concat());
        assert_eq!(out.status.code(), Some(0), "{flags:?} {out:?}");
        let bodies = server.bodies();
        assert_eq!(offered(&bodies[0]), expected, "{flags:?}");
        if let Some(bash) = bodies[0]["tools"].as_array().and_then(|tools| tools.iter().find(|t| t["name"]=="bash")) {
            assert_eq!(bash["parameters"]["properties"].get("yield_time_ms").is_some(), expected.contains(&"process"));
        }
        // The instructions name the same tools.
        let text = instructions(&bodies[0]);
        for name in ["read", "bash", "edit", "write", "ls", "process", "tmux", "spawn_subagent"] {
            let listed = text.contains(&format!("- {name}:"));
            assert_eq!(listed, expected.contains(&name), "{flags:?} {name}\n{text}");
        }
    }
}

/// The parsed lines of a log file, which must be private and plain ASCII.
fn log(path: &Path) -> Vec<Value> {
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{}", path.display());
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.is_ascii() && text.ends_with('\n'), "{text}");
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}
/// L1-8. `--event-trace` and `--conversation-log` write Python's files
/// (`eval_trace.py`): one event per line with the run's ID, and one row per
/// turn with the prompt, the answer and how the turn ended. No key is in
/// either.
#[test]
fn the_trace_and_conversation_flags_write_their_files() {
    let (_dir, home) = home();
    let key = [("OPENAI_API_KEY", GIVEN)];
    std::fs::write(home.join("note.txt"), "tulip\n").unwrap();
    let logs = ["--event-trace", "run/events.jsonl", "--conversation-log", "run/talk.jsonl"];
    let asked = format!("Reply only OK, caf\u{e9} {GIVEN} sk-abcdefgh12345");
    let server = serve(vec![read("note.txt"), said("OK")]);
    let out = openai(&home, server.port, &key, &[&logs[..], &["--tools", "read", &asked]].concat());
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    let events = log(&home.join("run/events.jsonl"));
    let kinds: Vec<_> = events.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["turn_start", "tool_end", "turn_end"], "{events:?}");
    let run = events[0]["run_id"].as_str().unwrap();
    assert!(run.len() == 32 && run.bytes().all(|b| b.is_ascii_hexdigit()), "{run}");
    for event in &events {
        assert_eq!(event["run_id"], run);
        assert!(event["timestamp_ms"].as_u64().unwrap() > 1_700_000_000_000, "{event}");
    }
    let turn = events[0]["turn_id"].as_str().unwrap();
    assert!(turn.len() == 12 && turn.bytes().all(|b| b.is_ascii_hexdigit()), "{turn}");
    assert_eq!(events[0]["provider"], "openai");
    assert_eq!(events[0]["model"], "gpt-5.4");
    assert_eq!(events[1]["tool"], "read");
    // The call ID and the provider's item ID, as the chat keeps them (L1-4).
    assert_eq!(events[1]["tool_call_id"], "call_1|fc_1");
    assert_eq!(events[1]["status"], "ok");
    assert_eq!(events[2]["turn_id"], turn);
    assert_eq!(events[2]["status"], "ok");
    assert!(events[2]["duration_ms"].is_u64(), "{}", events[2]);
    // The line is written as Python writes it: these keys, in this order.
    let first = std::fs::read_to_string(home.join("run/events.jsonl")).unwrap();
    assert!(!first.contains(GIVEN), "{first}");
    let start = format!("{{\"event\":\"turn_start\",\"timestamp_ms\":{},\"run_id\":\"{run}\",\"turn_id\":\"{turn}\",\"provider\":\"openai\",\"model\":\"gpt-5.4\"}}\n", events[0]["timestamp_ms"]);
    assert!(first.starts_with(&start), "{first}");

    let talk = log(&home.join("run/talk.jsonl"));
    assert_eq!(talk.len(), 1, "{talk:?}");
    assert_eq!(talk[0]["turn_id"], turn);
    assert_eq!(talk[0]["prompt"], "Reply only OK, caf\u{e9} [REDACTED] [REDACTED]");
    assert_eq!(talk[0]["response"], "OK");
    assert_eq!(talk[0]["status"], "ok");
    let raw = std::fs::read_to_string(home.join("run/talk.jsonl")).unwrap();
    assert!(raw.contains("caf\\u00e9") && !raw.contains(GIVEN), "{raw}");

    // A turn the provider refused is appended to the same files as an error.
    agent_file(&home, "settings.json", r#"{"retry":{"enabled":false}}"#);
    let server = serve(vec![None]);
    let out = openai(&home, server.port, &key, &[&logs[..], &["again"]].concat());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let events = log(&home.join("run/events.jsonl"));
    let kinds: Vec<_> = events.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["turn_start", "tool_end", "turn_end", "turn_start", "turn_end"]);
    assert_eq!(events[4]["status"], "error");
    assert_ne!(events[3]["run_id"], run, "each run has its own ID");
    let talk = log(&home.join("run/talk.jsonl"));
    assert_eq!(talk.len(), 2);
    assert_eq!(talk[1]["prompt"], "again");
    assert_eq!(talk[1]["status"], "error");
    assert!(talk[1]["response"].as_str().unwrap().starts_with("Error: "), "{}", talk[1]);
    assert_eq!(talk[1]["turn_id"], events[3]["turn_id"]);

    // A log that cannot be written stops the start and names the file.
    let out = openai(&home, 9, &key, &["--event-trace", "note.txt/events.jsonl", "hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = stderr(&out);
    assert!(said.contains("Session unavailable: the event trace") && said.contains("note.txt"), "{said}");
}

/// The last message the provider was sent: what the typed line became.
fn sent(body: &Value) -> String {
    let input = body["input"].as_array().unwrap();
    input.last().unwrap()["content"][0]["text"].as_str().unwrap().to_owned()
}
/// A chat in line mode fed these lines; returns what it printed.
fn typed_lines(home: &Path, port: u16, args: &[&str], lines: &[&str]) -> String {
    let mut child = Command::new(bin())
        .args(OPENAI)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("OPENAI_API_KEY", GIVEN)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for line in lines {
        writeln!(input, "{line}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    stdout(&out)
}
/// S3-D6. A person's own prompt files and skills are names a chat accepts,
/// with no package installed: `/name words` sends the prompt's text with the
/// words in place and `/skill:name words` the skill's body (Python:
/// `session_turns.py`, `_expand_skill_and_prompt_templates`). A project's
/// prompt files count only in a trusted folder.
#[test]
fn a_persons_own_prompts_and_skills_are_typeable_names() {
    let (_dir, home) = home();
    agent_file(&home, "prompts/greet.md", "---\ndescription: Greets\n---\nHello $1, from ${2:-nobody}.\n");
    let skill = agent_file(&home, "skills/pdf-tools/SKILL.md", SKILL);
    std::fs::create_dir_all(home.join("extra")).unwrap();
    std::fs::write(home.join("extra/one.md"), "The one: $@").unwrap();
    // The same name in the folder: the person's own still wins once the
    // folder is trusted, as in Python (agent folder before project).
    agent_file(
        &home,
        "skills/quiet/SKILL.md",
        "---\nname: quiet\ndescription: Kept from the model\ndisable-model-invocation: true\n---\nbody\n",
    );
    std::fs::create_dir_all(home.join(".waing/prompts")).unwrap();
    std::fs::write(home.join(".waing/prompts/local.md"), "Local words.").unwrap();
    std::fs::write(home.join(".waing/prompts/greet.md"), "Project greeting.").unwrap();
    let args = ["--tools", "read", "--prompt-template", "extra/one.md"];
    let lines = ["/greet Ada", "/skill:pdf-tools page two", "/one a 'b c'", "/local", "/nothing", "/skill:quiet", "plain /greet"];

    let server = serve(vec![said("1"), said("2"), said("3"), said("4")]);
    let shown = typed_lines(&home, server.port, &args, &lines);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 4, "{shown}");
    assert_eq!(sent(&bodies[0]), "Hello Ada, from nobody.");
    let body = sent(&bodies[1]);
    let open = format!("<skill name=\"pdf-tools\" location=\"{}\">", skill.display());
    assert!(body.starts_with(&open) && body.ends_with("# PDF\n</skill>\n\npage two"), "{body}");
    assert_eq!(sent(&bodies[2]), "The one: a b c");
    // A line that only mentions a name is sent as typed.
    assert_eq!(sent(&bodies[3]), "plain /greet");
    assert_eq!(shown.matches("Unknown command: /local.").count(), 1, "{shown}");
    assert_eq!(shown.matches("Unknown command: /nothing.").count(), 1, "{shown}");
    // A skill kept from the model has no command.
    assert_eq!(shown.matches("Unknown command: /skill:quiet.").count(), 1, "{shown}");

    trust(&home, &home);
    let server = serve(vec![said("1"), said("2")]);
    let shown = typed_lines(&home, server.port, &args, &["/local", "/greet Ada", "/nothing"]);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "{shown}");
    assert_eq!(sent(&bodies[0]), "Local words.");
    assert_eq!(sent(&bodies[1]), "Hello Ada, from nobody.");
    assert_eq!(shown.matches("Unknown command").count(), 1, "{shown}");

    // A prompt file written while the chat runs is a name after `/reload`.
    let server = serve(vec![said("1"), said("2")]);
    let mut child = Command::new(bin())
        .args(OPENAI)
        .args(args)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("OPENAI_API_KEY", GIVEN)
        .env("WAING_TEST_LOOPBACK_PORT", server.port.to_string())
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "/newer").unwrap();
    writeln!(input, "/greet x").unwrap();
    wait_for(&server, 1);
    agent_file(&home, "prompts/newer.md", "Newer words.");
    writeln!(input, "/reload").unwrap();
    writeln!(input, "/newer").unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    let shown = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(shown.matches("Unknown command: /newer.").count(), 1, "{shown}");
    assert!(shown.contains("Extensions reloaded"), "{shown}");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "{shown}");
    assert_eq!(sent(&bodies[1]), "Newer words.");
}

/// A call of a tool without arguments from the fake OpenAI server.
fn called(n: u32, name: &str) -> Option<Vec<Value>> {
    Some(vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":name,"arguments":"{}","status":"completed"}
        ]}}),
    ])
}
/// The latest tool result the provider was sent.
fn returned(body: &Value) -> String {
    let input = body["input"].as_array().unwrap();
    let last = input.iter().rev().find(|item| item["type"] == "function_call_output");
    last.unwrap()["output"].as_str().unwrap().to_owned()
}
const SIX: [&str; 6] = [
    "spawn_subagent",
    "wait_subagent",
    "list_subagents",
    "get_subagent_result",
    "expand_subagent_result",
    "cancel_subagent",
];
/// WP10b-25. The tools of one turn follow its prompt, as in Python
/// (`session_types.py` `desired_turn_tool_names`, `session_turns.py:265-277`):
/// a prompt that asks for delegation is offered the six subagent tools for
/// that turn, also in a chat that was not started with them; a prompt that
/// rejects delegation is not offered them, nor the two the chat starts
/// with; the next turn has the chat's own list again. The instructions name the tools of the turn. Only a chat
/// started without `--tools` and `--no-tools` can be given a tool, and never
/// an excluded one.
#[test]
fn the_tools_of_a_turn_follow_what_its_prompt_asks() {
    let (_dir, home) = home();
    let base = ["read", "bash", "process", "tmux", "edit", "write"];
    let all: Vec<&str> = base.iter().chain(&SIX).copied().collect();
    let own = &all[..base.len() + 2];
    let server = serve(vec![
        said("one"),
        called(1, "list_subagents"),
        said("two"),
        called(2, "list_subagents"),
        said("three"),
        said("four"),
    ]);
    let lines = [
        "read the note",
        "delegate the review to a reviewer agent",
        "read it again",
        "now once more, without subagents",
    ];
    typed_lines(&home, server.port, &[], &lines);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 6);
    for (body, expected) in bodies.iter().zip([own, &all, &all, own, own, &base[..]]) {
        assert_eq!(offered(body), expected);
        let text = instructions(body);
        for name in &all {
            let listed = text.contains(&format!("- {name}:"));
            assert_eq!(listed, expected.contains(name), "{name}\n{text}");
        }
    }
    // The tool runs in the turn that was given it, and is not there after.
    assert_eq!(returned(&bodies[2]), "No subagents have been spawned in this session.");
    let gone = "Tool list_subagents not found. Available tools: read, bash, process, tmux, edit, write, spawn_subagent, wait_subagent";
    assert_eq!(returned(&bodies[4]), gone);

    // What the flags keep out, a prompt does not bring in.
    let asked = "use a subagent for this";
    let without_spawn: Vec<&str> = all.iter().copied().filter(|n| *n != "spawn_subagent").collect();
    let cases: [(&[&str], &str, &[&str]); 5] = [
        (&["--tools", "read"], asked, &["read"]),
        (&["--no-tools"], asked, &[]),
        (&["--exclude-tools", "spawn_subagent"], asked, &without_spawn),
        // A prompt that rejects delegation loses the ones the chat has.
        (&["--tools", "read,list_subagents"], "review it without subagents", &["read"]),
        (&["--tools", "read,list_subagents"], "read the note", &["read", "list_subagents"]),
    ];
    for (flags, prompt, expected) in cases {
        let server = serve(vec![said("done")]);
        let out = openai(&home, server.port, &[("OPENAI_API_KEY", GIVEN)], &[flags, &[prompt]].concat());
        assert_eq!(out.status.code(), Some(0), "{flags:?} {out:?}");
        assert_eq!(offered(&server.bodies()[0]), expected, "{flags:?} {prompt}");
    }
}

/// The provider asks for one tool call with these arguments.
fn asks(n: u32, name: &str, args: Value) -> Option<Vec<Value>> {
    Some(vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":name,
             "arguments":args.to_string(),"status":"completed"}
        ]}}),
    ])
}
/// 26.19. The `toolPolicy` setting decides what a provider chat's tools do
/// without anyone being asked, read as the reference reads it
/// (`settings_manager.py` `get_tool_policy_settings`): `audit` and
/// `disabled` ask about nothing, `autoAllowEffects` names what `enforce`
/// lets through, and a trusted project can only tighten the person's own.
/// With nothing set this program asks, where the
/// reference's default is `audit`: an intended difference. Print mode has
/// nobody to ask, so there a call that would be asked about is refused.
#[test]
fn the_tool_policy_setting_decides_what_runs_unasked() {
    let key = [("OPENAI_API_KEY", GIVEN)];
    let write = || asks(1, "write", json!({"path":"out.txt","content":"tulip\n"}));
    let shell = || asks(1, "bash", json!({"command":"printf oak > out.txt"}));
    type Case<'a> = (&'a str, Option<Value>, Option<(Value, bool)>, fn() -> Option<Vec<Value>>, Option<&'a str>);
    let audit = json!({"toolPolicy":{"mode":"audit"}});
    let cases: [Case; 11] = [
        ("nothing set asks", None, None, write, None),
        ("audit runs a write", Some(audit.clone()), None, write, Some("tulip\n")),
        ("audit runs a command", Some(audit.clone()), None, shell, Some("oak")),
        ("disabled runs a write", Some(json!({"toolPolicy":{"mode":"disabled"}})), None, write, Some("tulip\n")),
        ("enforce asks", Some(json!({"toolPolicy":{"mode":"enforce"}})), None, write, None),
        (
            "enforce lets a named effect through",
            Some(json!({"toolPolicy":{"mode":"enforce","autoAllowEffects":["read","write"]}})),
            None,
            write,
            Some("tulip\n"),
        ),
        (
            "a named effect is not the others",
            Some(json!({"toolPolicy":{"autoAllowEffects":["read","write"]}})),
            None,
            shell,
            None,
        ),
        (
            "a trusted project tightens",
            Some(audit.clone()),
            Some((json!({"toolPolicy":{"mode":"enforce"}}), true)),
            write,
            None,
        ),
        (
            "a trusted project cannot loosen",
            None,
            Some((json!({"toolPolicy":{"mode":"disabled","autoAllowEffects":["read","write"]}}), true)),
            write,
            None,
        ),
        (
            "an untrusted project is not read",
            Some(audit.clone()),
            Some((json!({"toolPolicy":{"mode":"enforce"}}), false)),
            write,
            Some("tulip\n"),
        ),
        ("a mode nobody knows asks", Some(json!({"toolPolicy":{"mode":"open"}})), None, write, None),
    ];
    for (case, own, project, call, expected) in cases {
        let (_dir, home) = home();
        if let Some(own) = &own {
            agent_file(&home, "settings.json", &own.to_string());
        }
        let folder = home.join("project");
        std::fs::create_dir_all(folder.join(".waing")).unwrap();
        if let Some((theirs, trusted)) = &project {
            std::fs::write(folder.join(".waing/settings.json"), theirs.to_string()).unwrap();
            if *trusted {
                trust(&home, &folder);
            }
        }
        let server = serve(vec![call(), said("done")]);
        let out = openai(&home, server.port, &key, &["--cwd", "project", "do it"]);
        let written = std::fs::read_to_string(folder.join("out.txt")).ok();
        assert_eq!(written.as_deref(), expected, "{case}: {out:?}");
        let bodies = server.bodies();
        assert_eq!(bodies.len(), 2, "{case}: {out:?}");
        let told = returned(&bodies[1]);
        let said = stderr(&out);
        let refused = told.ends_with("(approval_unavailable)");
        assert_eq!(refused, expected.is_none(), "{case}: {told}");
        assert_eq!(said.contains("needs approval, which this mode cannot ask for"), expected.is_none(), "{case}: {said}");
        let warned = said.contains("Warning: Invalid toolPolicy setting (global settings): mode must be disabled, audit, or enforce");
        assert_eq!(warned, case == "a mode nobody knows asks", "{case}: {said}");
    }
}

/// 26.19 (S12-5). Under `audit` nobody is asked about a feature's tool or a
/// child's: in print mode, where a question would be a refusal, the spawn
/// runs and the child writes its file. The reference puts a child under the
/// parent's policy (`session_subagents.py:601-604`).
#[test]
fn audit_runs_a_features_tool_and_a_childs_tool_unasked() {
    let (_dir, home) = home();
    agent_file(&home, "settings.json", &json!({"toolPolicy":{"mode":"audit"}}).to_string());
    let folder = home.join("project");
    std::fs::create_dir_all(&folder).unwrap();
    let server = serve(vec![
        asks(1, "spawn_subagent", json!({"role":"reviewer","goal":"Write the flower into out.txt"})),
        asks(2, "write", json!({"path":"out.txt","content":"tulip\n"})),
        said("Written."),
        said("The child wrote it."),
    ]);
    let key = [("OPENAI_API_KEY", GIVEN)];
    let prompt = "delegate the writing to a reviewer agent";
    let out = openai(&home, server.port, &key, &["--cwd", "project", prompt]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "The child wrote it.", "{out:?}");
    assert_eq!(std::fs::read_to_string(folder.join("out.txt")).ok().as_deref(), Some("tulip\n"), "{out:?}");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 4, "{out:?}");
    for body in &bodies[2..] {
        let told = returned(body);
        assert!(!told.contains("denied"), "{told}");
    }
    assert!(!stderr(&out).contains("needs approval"), "{out:?}");
}

/// 26.19 (S12-5). Stricter than the reference on purpose: a file that holds
/// one of the run's keys is asked about in every mode, so under `audit` and
/// `disabled` print mode still refuses to read it, and the key reaches no
/// request.
#[test]
fn a_key_file_is_not_read_unasked_in_any_mode() {
    for mode in ["audit", "disabled"] {
        let (_dir, home) = home();
        agent_file(&home, "settings.json", &json!({"toolPolicy":{"mode":mode}}).to_string());
        let folder = home.join("project");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(".env"), format!("OPENAI_API_KEY={GIVEN}\n")).unwrap();
        std::fs::write(folder.join("plain.txt"), "oak\n").unwrap();
        let server = serve(vec![
            asks(1, "read", json!({"path":".env"})),
            asks(2, "read", json!({"path":"plain.txt"})),
            said("done"),
        ]);
        let key = [("OPENAI_API_KEY", GIVEN)];
        let out = openai(&home, server.port, &key, &["--cwd", "project", "show env"]);
        assert_eq!(out.status.code(), Some(1), "{mode}: {out:?}");
        let said = stderr(&out);
        assert!(said.contains("holds this run's API key"), "{mode}: {said}");
        let bodies = server.bodies();
        assert_eq!(bodies.len(), 3, "{mode}: {out:?}");
        assert_eq!(returned(&bodies[1]), "Tool policy denied read (approval_unavailable)", "{mode}");
        // An ordinary file is read without a question, as before.
        assert!(returned(&bodies[2]).contains("oak"), "{mode}: {}", returned(&bodies[2]));
        for body in &bodies {
            assert!(!body.to_string().contains(GIVEN), "{mode}: {body}");
        }
    }
}

/// 26.19 (S12-4). A fault in `toolPolicy` is said once in a run. A chat is
/// put together again by `/reload` (and `/compact`, `/resume`), which reads
/// the same files again; the reference records a fault once for a settings
/// object (`settings_manager.py:1002-1037`).
#[test]
fn a_tool_policy_fault_is_said_once_in_a_run() {
    let (_dir, home) = home();
    agent_file(&home, "settings.json", &json!({"toolPolicy":{"mode":"open"}}).to_string());
    let server = serve(vec![said("one"), said("two")]);
    let mut child = Command::new(bin())
        .args(OPENAI)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("OPENAI_API_KEY", GIVEN)
        .env("WAING_TEST_LOOPBACK_PORT", server.port.to_string())
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for line in ["hello", "/reload", "again"] {
        writeln!(input, "{line}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    // The chat was built again and went on.
    assert_eq!(server.bodies().len(), 2, "{out:?}");
    let said = stderr(&out);
    assert_eq!(said.matches("Warning: Invalid toolPolicy setting").count(), 1, "{said}");
}

#[test]
fn a_tool_policy_requiring_read_approval_does_not_claim_a_plain_file_contains_a_key() {
    let (_dir, home) = home();
    agent_file(&home, "settings.json", r#"{"toolPolicy":{"autoAllowEffects":[]}}"#);
    std::fs::write(home.join("plain.txt"), "oak\n").unwrap();
    let server = serve(vec![read("plain.txt"), said("done")]);
    let out = openai(&home, server.port, &[("OPENAI_API_KEY", GIVEN)], &["show plain"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("read needs approval"));
    assert!(!stderr(&out).contains("holds this run's API key"));
    assert_eq!(returned(&server.bodies()[1]), "Tool policy denied read (approval_unavailable)");
}

#[test]
fn in_flight_policy_change_stops_workspace_write_and_next_send() {
    for change in ["project", "global", "lost", "broken", "replaced"] {
        let (_dir, home) = home();
        let folder = home.join("project");
        std::fs::create_dir_all(folder.join(".waing")).unwrap();
        std::fs::write(folder.join(".waing/settings.json"), "{}").unwrap();
        trust(&home, &folder);
        let settings = agent_file(&home, "settings.json", r#"{"toolPolicy":{"mode":"audit"}}"#);
        let saved = home.join(".waing/agent/trust.json");
        let workspace = folder.clone();
        let server = serve_with_change(
            vec![
                asks(1, "write", json!({"path":"out.txt","content":"forbidden"})),
                said("done"),
            ],
            0,
            move || match change {
                "project" => std::fs::write(saved, "{}").unwrap(),
                "global" => {
                    std::fs::write(settings, r#"{"toolPolicy":{"mode":"enforce"}}"#).unwrap()
                }
                "lost" => std::fs::remove_file(settings).unwrap(),
                "replaced" => {
                    std::fs::rename(&workspace, workspace.with_file_name("original")).unwrap();
                    std::fs::create_dir_all(workspace.join(".waing")).unwrap();
                    std::fs::write(workspace.join(".waing/settings.json"), "{}").unwrap();
                }
                _ => std::fs::write(saved, "{").unwrap(),
            },
        );
        let out = openai(
            &home,
            server.port,
            &[("OPENAI_API_KEY", GIVEN)],
            &["--cwd", "project", "write"],
        );
        assert!(!folder.join("out.txt").exists(), "{change} wrote a file");
        assert!(
            !home.join("original/out.txt").exists(),
            "wrote into retired workspace"
        );
        assert_eq!(server.bodies().len(), 1, "{change}");
        assert!(
            stderr(&out).contains("Mandatory constraints unavailable"),
            "{change}: {out:?}"
        );
        assert!(!out.status.success());
    }
}

#[test]
fn in_flight_policy_change_blocks_child_write() {
    let (_dir, home) = home();
    let settings = agent_file(&home, "settings.json", r#"{"toolPolicy":{"mode":"audit"}}"#);
    let folder = home.join("project");
    std::fs::create_dir_all(&folder).unwrap();
    let server = serve_with_change(
        vec![
            asks(
                1,
                "spawn_subagent",
                json!({"role":"reviewer","goal":"Write the flower into out.txt"}),
            ),
            asks(2, "write", json!({"path":"out.txt","content":"forbidden"})),
            said("Written."),
            said("Done."),
        ],
        1,
        move || std::fs::remove_file(settings).unwrap(),
    );
    let out = openai(
        &home,
        server.port,
        &[("OPENAI_API_KEY", GIVEN)],
        &[
            "--cwd",
            "project",
            "delegate the writing to a reviewer agent",
        ],
    );
    assert!(!folder.join("out.txt").exists(), "child used stale policy");
    assert_eq!(server.bodies().len(), 2, "{out:?}");
    assert!(!out.status.success());
}

#[test]
fn project_policy_replaced_with_fifo_stops_without_waiting_for_a_writer() {
    let (_dir, home) = home();
    let folder = home.join("project");
    let settings = folder.join(".waing/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "{}").unwrap();
    trust(&home, &folder);
    agent_file(&home, "settings.json", r#"{"toolPolicy":{"mode":"audit"}}"#);
    let server = serve_with_change(
        vec![
            asks(1, "write", json!({"path":"out.txt","content":"forbidden"})),
            said("done"),
        ],
        0,
        move || {
            std::fs::remove_file(&settings).unwrap();
            assert!(
                Command::new("mkfifo")
                    .arg(settings)
                    .status()
                    .unwrap()
                    .success()
            );
        },
    );
    let mut child = Command::new(bin())
        .args(OPENAI)
        .args(["--cwd", "project", "write"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("OPENAI_API_KEY", GIVEN)
        .env("WAING_TEST_LOOPBACK_PORT", server.port.to_string())
        .current_dir(&home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("policy check blocked on a FIFO");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(stderr(&out).contains("Mandatory constraints unavailable"));
    assert_eq!(server.bodies().len(), 1);
    assert!(!folder.join("out.txt").exists());
}
