#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! The `lsp` tool end to end through the program against a local fake
//! OpenAI server and a disposable shell language server: offered only when
//! a server is configured, approved by a person in the terminal chat,
//! refused where nobody can be asked. No network. Set WAING_BIN to check
//! a packaged binary instead.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    os::{fd::FromRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The one document: the emoji is two UTF-16 units and four UTF-8 bytes.
const TEXT: &str = "a😀b\nsecond\n";
/// A language server in the shell. It answers in UTF-8 offsets and appends
/// every message it gets to `log` in its folder.
const SERVER: &str = r#"
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
reply() { send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$1}"; }
at() { printf '{"start":{"line":%s,"character":%s},"end":{"line":%s,"character":%s}}' "$1" "$2" "$3" "$4"; }
while IFS= read -r header; do
 n=$(printf %s "$header" | tr -cd '0-9')
 IFS= read -r empty
 body=$(dd bs=1 count="$n" 2>/dev/null)
 printf '%s\n' "$body" >> log
 id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 case "$body" in
 *'"method":"initialize"'*) reply '{"capabilities":{"positionEncoding":"utf-8"}}' ;;
 *'"method":"textDocument/hover"'*) reply '{"contents":{"kind":"plaintext","value":"a letter"}}' ;;
 *'"method":"textDocument/definition"'*) reply "[{\"uri\":\"file://$PWD/a.txt\",\"range\":$(at 0 5 0 6)},{\"uri\":\"file:///etc/hosts\",\"range\":$(at 0 0 0 1)}]" ;;
 *'"method":"textDocument/diagnostic"'*) reply "{\"kind\":\"full\",\"items\":[{\"range\":$(at 1 0 1 6),\"message\":\"unused\",\"severity\":2}]}" ;;
 *'"method":"textDocument/rename"'*) reply "{\"changes\":{\"file://$PWD/a.txt\":[{\"range\":$(at 0 5 0 6),\"newText\":\"c\"},{\"range\":$(at 1 0 1 6),\"newText\":\"2nd\"}]}}" ;;
 *'"method":"textDocument/codeAction"'*) reply "[{\"title\":\"Shout\",\"kind\":\"quickfix\",\"edit\":{\"changes\":{\"file://$PWD/a.txt\":[{\"range\":$(at 1 0 1 1),\"newText\":\"S\"}]}}},{\"title\":\"Run\",\"command\":{\"title\":\"r\",\"command\":\"r\"}}]" ;;
 *'"method":"shutdown"'*) reply 'null' ;;
 *'"method":"exit"'*) exit 0 ;;
 esac
done
"#;
fn servers() -> Value {
    json!([{
        "name": "fake", "command": "/bin/bash", "args": ["-c", SERVER],
        "languages": ["plaintext"], "extensions": {".txt": "plaintext"},
        "initializationOptions": {"flavour": "test"},
    }])
}
/// What the language server was sent, by method.
fn sent(home: &Path, method: &str) -> Vec<Value> {
    let log = std::fs::read_to_string(home.join("log")).unwrap_or_default();
    let all = log.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
    all.filter(|v| v["method"] == method).collect()
}

/// Not a credential. The loopback client never sends it anywhere.
const KEY: &str = "synthetic-key-for-tests-0123456789";

/// A fake OpenAI Responses server. Each request gets the next reply, in
/// which PREVIEW_TOKEN and ACTION_TOKEN stand for the last such token the
/// request holds: a model can only name a token it was given.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
}
fn serve(replies: Vec<Vec<Value>>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(vec![]));
    let b = bodies.clone();
    std::thread::spawn(move || {
        for frames in replies {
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
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            b.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let text = String::from_utf8_lossy(&body).into_owned();
            let last = |prefix: &str| {
                let found = text.rmatch_indices(prefix).filter_map(|(at, _)| {
                    let token = text.get(at..at + prefix.len() + 32)?;
                    let hex = token[prefix.len()..].bytes().all(|b| b.is_ascii_hexdigit());
                    hex.then(|| token.to_owned())
                });
                { found }.next()
            };
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            for f in frames {
                let mut f = f.to_string();
                for (name, prefix) in [("PREVIEW_TOKEN", "lsp-preview-"), ("ACTION_TOKEN", "lsp-action-")] {
                    if let Some(token) = last(prefix) {
                        f = f.replace(name, &token);
                    }
                }
                let _ = write!(socket, "data: {f}\n\n");
            }
        }
    });
    Server { port, bodies }
}
impl Server {
    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
}
fn said(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ]
}
/// A call with its own ID: a chat refuses an ID it has already run.
fn call(n: u32, arguments: Value) -> Vec<Value> {
    vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":"lsp","arguments":arguments.to_string(),"status":"completed"}
        ]}}),
    ]
}
/// The latest tool result the model was sent.
fn result(body: &Value) -> String {
    let items = body["input"].as_array().unwrap().iter().rev();
    let found = items.clone().find(|i| i["type"] == "function_call_output");
    let output = &found.unwrap_or_else(|| panic!("no result in {body}"))["output"];
    output.as_str().unwrap().to_owned()
}
fn tool<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body["tools"].as_array()?.iter().find(|t| t["name"] == name)
}

/// A home whose settings hold `languageServers`, with one text file.
fn home(servers: Value) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    for folder in [home.join(".waing"), agent.clone()] {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let settings = json!({"languageServers": servers}).to_string();
    std::fs::write(agent.join("settings.json"), settings).unwrap();
    std::fs::write(home.join("a.txt"), TEXT).unwrap();
    (dir, home)
}
fn command(home: &Path, port: u16, args: &[&str]) -> Command {
    let mut c = Command::new(
        std::env::var_os("WAING_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into()),
    );
    c.args(["--provider", "openai", "--model", "gpt-5.4", "--approve"])
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("OPENAI_API_KEY", KEY)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home);
    c
}
fn print(home: &Path, port: u16, args: &[&str]) -> Output {
    command(home, port, args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The full-screen chat on a terminal of its own.
struct Terminal {
    child: Child,
    master: File,
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Terminal {
    fn start(home: &Path, port: u16, args: &[&str]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 160,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty returns two new descriptors owned by the files below.
        let (master, slave) = unsafe {
            let none = std::ptr::null_mut();
            assert_eq!(
                libc::openpty(&mut master, &mut slave, none, none.cast(), &mut size),
                0
            );
            for fd in [master, slave] {
                assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        let end = || Stdio::from(slave.try_clone().unwrap());
        let child = command(home, port, args)
            .stdin(end())
            .stdout(end())
            .stderr(end())
            .spawn()
            .unwrap();
        let seen = Arc::new(Mutex::new(vec![]));
        let (mut reader, log) = (master.try_clone().unwrap(), seen.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                log.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        let t = Self {
            child,
            master,
            seen,
        };
        t.since(0, "waing>");
        t
    }
    fn mark(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
    /// Wait for `text` drawn after `mark`.
    fn since(&self, mark: usize, text: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        let shown = || String::from_utf8_lossy(&self.seen.lock().unwrap()[mark..]).into_owned();
        while !shown().contains(text) {
            assert!(Instant::now() < end, "{text}: {:?}", shown());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Send a prompt, wait for the approval panel and longer than its input
    /// drain, answer it, and wait for the model's last words.
    fn turn(&mut self, prompt: &str, answer: &str, last: &str) {
        let mark = self.mark();
        self.press(&format!("{prompt}\r"));
        self.since(mark, "Tool approval: lsp");
        std::thread::sleep(Duration::from_millis(400));
        self.press(answer);
        self.since(mark, last);
    }
    fn press(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }
    fn finish(&mut self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < end, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Captured from `create_lsp_tool_definition` on the Python reference
/// (language_services/tool.py:39-71, 640-664).
const DESCRIPTION: &str = "Query configured language servers with zero-based lines and UTF-16 character offsets. Language servers are user-managed and bounded by Waing.";
const PARAMETERS: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["status","diagnostics","symbols","hover","definition","references","code_actions","rename_preview","code_action_preview","apply"]},"path":{"type":"string"},"query":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0},"start":{"type":"object","properties":{"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}},"required":["line","character"],"additionalProperties":false},"end":{"type":"object","properties":{"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}},"required":["line","character"],"additionalProperties":false},"newName":{"type":"string","minLength":1},"actionToken":{"type":"string","pattern":"^lsp-action-[0-9a-f]{32}$"},"previewToken":{"type":"string","pattern":"^lsp-preview-[0-9a-f]{32}$"}},"required":["action"],"additionalProperties":false}"#;

#[test]
fn the_model_is_offered_lsp_only_when_a_server_is_configured() {
    let (_dir, on) = home(servers());
    let server = serve(vec![said("ok")]);
    let out = print(&on, server.port, &["--no-session", "--tools", "read,lsp", "hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let body = &server.bodies()[0];
    let offered = tool(body, "lsp").unwrap_or_else(|| panic!("{body}"));
    assert_eq!(offered["description"], DESCRIPTION);
    assert_eq!(
        offered["parameters"],
        serde_json::from_str::<Value>(PARAMETERS).unwrap()
    );
    let instructions = body["input"][0]["content"].as_str().unwrap();
    for line in [
        "- lsp: Use configured language intelligence for diagnostics, symbols, and navigation",
        "- Use zero-based LSP line numbers and UTF-16 code-unit character offsets.",
    ] {
        assert!(instructions.contains(line), "{line}: {instructions}");
    }
    // No server is started until a call is approved.
    assert!(!on.join("log").exists());

    // Unset, empty, or only an unusable entry: there is no such tool.
    let unusable = json!([{"name": "x", "command": "a b", "languages": ["t"], "extensions": {".t": "t"}}]);
    for setting in [json!(null), json!([]), unusable] {
        let (_dir, off) = home(setting.clone());
        let server = serve(vec![said("ok")]);
        let out = print(&off, server.port, &["--no-session", "--tools", "read,lsp", "hello"]);
        assert_eq!(out.status.code(), Some(1), "{setting}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("Remove lsp from --tools"), "{stderr}");
        assert!(server.bodies().is_empty());
    }
    // The person is told why an entry was left out, even when it was the
    // only one (Python settings_manager.py:888-894).
    let secret = json!([{"name": "x", "command": "/bin/true", "languages": ["t"],
        "extensions": {".t": "t"}, "initializationOptions": {"a": {"apiToken": "x"}}}]);
    for (setting, why) in [
        (json!([{"name": "x", "command": "a b", "languages": ["t"], "extensions": {".t": "t"}}]),
            "Invalid languageServers[0]: "),
        (secret, "Invalid languageServers[0]: languageServers initializationOptions contains sensitive key 'a.apiToken'"),
    ] {
        let (_dir, off) = home(setting);
        let server = serve(vec![said("ok")]);
        let out = print(&off, server.port, &["--no-session", "--tools", "read", "hello"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(why), "{why}: {stderr}");
    }
}

#[test]
fn a_person_approves_each_call_and_the_answers_are_in_the_models_units() {
    let (_dir, home) = home(servers());
    let server = serve(vec![
        call(1, json!({"action":"hover","path":"a.txt","line":0,"character":3})),
        said("Hovered."),
        call(2, json!({"action":"definition","path":"a.txt","line":0,"character":3})),
        said("Defined."),
        call(3, json!({"action":"diagnostics","path":"a.txt"})),
        said("Checked."),
        call(4, json!({"action":"status"})),
        said("Listed."),
        call(5, json!({"action":"hover","path":"../outside.txt","line":0,"character":0})),
        said("Escaped."),
        call(6, json!({"action":"hover","path":"a.txt","line":0,"character":0})),
        said("Denied."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--no-session", "--tools", "lsp"]);
    t.turn("what is this", "1\r", "Hovered.");
    t.turn("where is it defined", "1\r", "Defined.");
    t.turn("any problems", "1\r", "Checked.");
    t.turn("which servers", "1\r", "Listed.");
    t.turn("and outside", "1\r", "Escaped.");
    t.turn("once more", "\x1b", "Denied.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));

    let hash = format!("{:x}", Sha256::digest(TEXT.as_bytes()));
    let bodies = server.bodies();
    assert_eq!(
        result(&bodies[1]),
        format!(r#"{{"contents":"a letter","documentHash":"{hash}","generation":1}}"#)
    );
    // UTF-16 offset 3 is UTF-8 offset 5 for the server, and back again; the
    // location outside the folder is counted, not shown.
    assert_eq!(
        sent(&home, "textDocument/hover")[0]["params"]["position"],
        json!({"line": 0, "character": 5})
    );
    assert_eq!(
        result(&bodies[3]),
        format!(
            r#"{{"documentHash":"{hash}","generation":1,"locations":[{{"path":"a.txt","range":{{"end":{{"character":4,"line":0}},"start":{{"character":3,"line":0}}}}}}],"omittedOutsideWorkspace":1}}"#
        )
    );
    assert_eq!(
        result(&bodies[5]),
        format!(
            r#"{{"diagnostics":[{{"message":"unused","range":{{"end":{{"character":6,"line":1}},"start":{{"character":0,"line":1}}}},"severity":2}}],"documentHash":"{hash}","generation":1}}"#
        )
    );
    assert_eq!(
        result(&bodies[7]),
        r#"{"active":1,"configGeneration":1,"configured":1,"limits":{"maxActiveServers":3,"maxRestarts":2,"requestSeconds":20.0,"restartWindowSeconds":60.0,"startupSeconds":10.0},"servers":[{"generation":1,"name":"fake","positionEncoding":"utf-8","restartExhausted":false,"running":true}]}"#
    );
    assert_eq!(result(&bodies[9]), "lsp path escapes the workspace");
    assert_eq!(result(&bodies[11]), "Tool policy denied lsp (approval_denied)");

    // One server for the whole chat, told the settings' options, the document
    // once, and stopped when the chat ended.
    let started = sent(&home, "initialize");
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0]["params"]["initializationOptions"], json!({"flavour": "test"}));
    let opened = sent(&home, "textDocument/didOpen");
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(opened[0]["params"]["textDocument"]["languageId"], "plaintext");
    assert_eq!(opened[0]["params"]["textDocument"]["text"], TEXT);
    assert_eq!(sent(&home, "textDocument/hover").len(), 1);
    assert_eq!(sent(&home, "shutdown").len(), 1);
    assert_eq!(sent(&home, "exit").len(), 1);
}

#[test]
fn an_edit_is_previewed_then_applied_once_by_its_token() {
    let (_dir, home) = home(servers());
    let server = serve(vec![
        call(1, json!({"action":"rename_preview","path":"a.txt","line":0,"character":3,"newName":"c"})),
        said("Previewed."),
        call(2, json!({"action":"apply","previewToken":"PREVIEW_TOKEN"})),
        said("Applied."),
        call(3, json!({"action":"apply","previewToken":"PREVIEW_TOKEN"})),
        said("Refused."),
        call(4, json!({"action":"code_actions","path":"a.txt",
            "start":{"line":0,"character":3},"end":{"line":0,"character":4}})),
        said("Offered."),
        call(5, json!({"action":"code_action_preview","actionToken":"ACTION_TOKEN"})),
        said("Shown."),
        call(6, json!({"action":"apply","previewToken":"PREVIEW_TOKEN"})),
        said("Fixed."),
        call(7, json!({"action":"code_action_preview","actionToken":"ACTION_TOKEN"})),
        said("Spent."),
    ]);
    let file = home.join("a.txt");
    let mut t = Terminal::start(&home, server.port, &["--no-session", "--tools", "lsp"]);
    t.turn("rename it", "1\r", "Previewed.");
    // A preview writes nothing.
    assert_eq!(std::fs::read_to_string(&file).unwrap(), TEXT);
    t.turn("go on", "1\r", "Applied.");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a😀c\n2nd\n");
    t.turn("again", "1\r", "Refused.");
    t.turn("any fixes", "1\r", "Offered.");
    t.turn("show the fix", "1\r", "Shown.");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a😀c\n2nd\n");
    t.turn("do it", "1\r", "Fixed.");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a😀c\nSnd\n");
    t.turn("show it again", "1\r", "Spent.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));

    let hash = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
    let bodies = server.bodies();
    let shown: Value = serde_json::from_str(&result(&bodies[1])).unwrap();
    let token = shown["previewToken"].as_str().unwrap();
    assert!(token.starts_with("lsp-preview-") && token.len() == 44, "{token}");
    assert_eq!(
        shown,
        json!({
            "previewToken": token,
            "files": [{"path": "a.txt", "originalHash": hash(TEXT), "targetHash": hash("a😀c\n2nd\n"),
                "originalBytes": 14, "targetBytes": 11}],
            "diff": "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n-a😀b\n-second\n+a😀c\n+2nd\n",
            "serverGeneration": 1,
            "configGeneration": 1,
        })
    );
    let asked = &sent(&home, "textDocument/rename")[0]["params"];
    assert_eq!(asked["position"], json!({"line": 0, "character": 5}));
    assert_eq!(asked["newName"], "c");
    let applied = r#"{"applied":true,"changed":["a.txt"],"restored":[],"unresolved":[]}"#;
    assert_eq!(result(&bodies[3]), applied);
    assert_eq!(result(&bodies[5]), "unknown workspace edit preview token");

    let offered: Value = serde_json::from_str(&result(&bodies[7])).unwrap();
    assert_eq!(offered["documentHash"], hash("a😀c\n2nd\n"));
    let actions = offered["actions"].as_array().unwrap();
    let tokens: Vec<&str> = actions.iter().map(|a| a["actionToken"].as_str().unwrap()).collect();
    assert!(tokens.iter().all(|t| t.starts_with("lsp-action-")), "{tokens:?}");
    assert_eq!(
        offered["actions"],
        json!([
            {"title": "Run", "kind": null, "hasEdit": false, "hasCommand": true, "actionToken": tokens[0]},
            {"title": "Shout", "kind": "quickfix", "hasEdit": true, "hasCommand": false, "actionToken": tokens[1]},
        ])
    );
    assert_eq!(
        sent(&home, "textDocument/codeAction")[0]["params"]["range"],
        json!({"start": {"line": 0, "character": 5}, "end": {"line": 0, "character": 6}})
    );
    let fix: Value = serde_json::from_str(&result(&bodies[9])).unwrap();
    assert_eq!(fix["diff"], "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n a😀c\n-2nd\n+Snd\n");
    assert_eq!(result(&bodies[11]), applied);
    assert_eq!(result(&bodies[13]), "unknown code-action token");
}

/// A disposable language server that says who it is: its hover answer and
/// the `log-<label>` file in the folder it was started in name it.
const PEER: &str = r#"
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
reply() { send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$1}"; }
while IFS= read -r header; do
 n=$(printf %s "$header" | tr -cd '0-9')
 IFS= read -r empty
 body=$(dd bs=1 count="$n" 2>/dev/null)
 printf '%s\n' "$body" >> "log-$0"
 id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 case "$body" in
 *'"method":"initialize"'*) reply '{"capabilities":{}}' ;;
 *'"method":"textDocument/hover"'*) reply "{\"contents\":{\"kind\":\"plaintext\",\"value\":\"from $0\"}}" ;;
 *'"method":"shutdown"'*) reply 'null' ;;
 *'"method":"exit"'*) exit 0 ;;
 esac
done
"#;
fn peer(name: &str, label: &str, suffix: &str, markers: &[&str]) -> Value {
    json!({
        "name": name, "command": "/bin/bash", "args": ["-c", PEER, label],
        "languages": ["text"], "extensions": {suffix: "text"}, "rootMarkers": markers,
    })
}
/// A chat in a folder with the person's servers and the folder's own, that
/// hovers over each of `paths`; the answers the model got.
fn hovers(home: &Path, trusted: bool, paths: &[&str]) -> Vec<String> {
    let personal = json!([
        peer("py", "py", ".py", &[]),
        // Two servers for one suffix and no marker: the first listed wins.
        peer("first", "first", ".md", &[]),
        peer("second", "second", ".md", &[]),
        // The nearest marker wins over the order.
        peer("far", "far", ".c", &["far.marker"]),
        peer("near", "near", ".c", &["near.marker"]),
    ]);
    let project = json!([
        peer("rs", "rs", ".rs", &[]),
        peer("first", "first-of-the-project", ".md", &[]),
    ]);
    std::fs::write(home.join(".waing/agent/settings.json"), json!({"languageServers": personal}).to_string()).unwrap();
    std::fs::write(home.join(".waing/settings.json"), json!({"languageServers": project}).to_string()).unwrap();
    let answer = json!({home.to_str().unwrap(): trusted}).to_string();
    std::fs::write(home.join(".waing/agent/trust.json"), answer).unwrap();
    std::fs::create_dir_all(home.join("sub")).unwrap();
    for file in ["main.py", "main.rs", "notes.md", "sub/x.c", "far.marker", "sub/near.marker"] {
        std::fs::write(home.join(file), "text\n").unwrap();
    }
    let mut replies = vec![];
    for (n, path) in paths.iter().enumerate() {
        replies.push(call(n as u32 + 1, json!({"action":"hover","path":path,"line":0,"character":0})));
        replies.push(said(&format!("Answer {n}.")));
    }
    let server = serve(replies);
    let mut t = Terminal::start(home, server.port, &["--no-session", "--tools", "lsp"]);
    for n in 0..paths.len() {
        t.turn(&format!("hover {n}"), "1\r", &format!("Answer {n}."));
    }
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    (0..paths.len()).map(|n| result(&bodies[2 * n + 1])).collect()
}

/// LSP-K5: a trusted folder's servers are added to the person's by name
/// (Python `settings_manager.py:868-881`); each file goes to one server,
/// started in the root its markers choose.
#[test]
fn a_trusted_folder_adds_its_servers_to_the_persons_by_name() {
    let (_dir, home) = home(json!([]));
    let answers = hovers(&home, true, &["main.py", "main.rs", "notes.md", "sub/x.c"]);
    // The person's server is kept beside the folder's differently named one.
    assert!(answers[0].contains("from py"), "{answers:?}");
    assert!(answers[1].contains("from rs"), "{answers:?}");
    // The folder's entry stands where the person's of that name stood, so it
    // is still ahead of `second`.
    assert!(answers[2].contains("from first-of-the-project"), "{answers:?}");
    assert!(answers[3].contains("from near"), "{answers:?}");
    // Each server ran in its root: the workspace, or the nearest marker's folder.
    let logs = |folder: &str| -> Vec<String> {
        let found = std::fs::read_dir(home.join(folder)).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap());
        let mut logs: Vec<String> = found.filter(|name| name.starts_with("log-")).collect();
        logs.sort();
        logs
    };
    assert_eq!(logs(""), ["log-first-of-the-project", "log-py", "log-rs"]);
    assert_eq!(logs("sub"), ["log-near"]);
}

/// The control: a folder that is not trusted adds and replaces nothing.
#[test]
fn a_folder_that_is_not_trusted_changes_no_server() {
    let (_dir, home) = home(json!([]));
    let answers = hovers(&home, false, &["main.py", "main.rs", "notes.md"]);
    assert!(answers[0].contains("from py"), "{answers:?}");
    assert!(!answers[1].contains("from rs"), "{answers:?}");
    assert!(answers[2].contains("from first") && !answers[2].contains("project"), "{answers:?}");
    assert!(!home.join("log-rs").exists() && !home.join("log-first-of-the-project").exists());
}

#[test]
fn a_mode_that_cannot_ask_refuses_an_lsp_call() {
    let (_dir, home) = home(servers());
    let server = serve(vec![
        call(1, json!({"action":"hover","path":"a.txt","line":0,"character":0})),
        said("Refused."),
    ]);
    let out = print(&home, server.port, &["--no-session", "--tools", "lsp", "what is this"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("lsp needs approval"),
        "{out:?}"
    );
    assert_eq!(
        result(&server.bodies()[1]),
        "Tool policy denied lsp (approval_unavailable)"
    );
    assert!(!home.join("log").exists());
}
