#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! The `mcp` tool end to end through the program against a local fake
//! OpenAI server and a disposable shell MCP server: offered only when a
//! configuration file is there, approved by a person in the terminal chat,
//! refused where nobody can be asked. No network. Set WAING_BIN to check
//! a packaged binary instead.
use serde_json::{Value, json};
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

#[path = "mcp/error_redaction.rs"]
mod error_redaction;
#[path = "mcp/tool_images.rs"]
mod tool_images;

/// An MCP server in the shell: one JSON message a line. It appends every
/// message it gets to `log` in its folder and answers `whoami` with the
/// variable its configuration gives it.
const SERVER: &str = r#"
while IFS= read -r line; do
 printf '%s\n' "$line" >> log
 id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
 case "$line" in
 *'"method":"initialize"'*) reply '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}' ;;
 *'"method":"tools/list"'*) reply '{"tools":[{"name":"echo","description":"Echo  the text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}},{"name":"whoami","inputSchema":{"type":"object"}},{"name":"broken","inputSchema":{"type":"object"}}]}' ;;
 *'"method":"prompts/list"'*) reply '{"prompts":[{"name":"attachment","arguments":[{"name":"label","required":true}]}]}' ;;
 *'"method":"prompts/get"'*) reply '{"messages":[{"role":"user","content":{"type":"resource","resource":{"uri":"file:///attachment.bin","mimeType":"application/octet-stream","blob":"AQI="}}}]}' ;;
 *'"name":"whoami"'*) reply "{\"content\":[{\"type\":\"text\",\"text\":\"$MCP_WHO and ${HOME:-no home}\"}]}" ;;
 *'"name":"echo"'*) reply '{"content":[{"type":"text","text":"echoed"}],"structuredContent":{"ok":true}}' ;;
 *'"name":"broken"'*) reply '{"content":[{"type":"text","text":"it broke"}],"isError":true}' ;;
 esac
done
"#;
fn servers() -> Value {
    json!({"mcpServers": {"fake": {
        "command": "/bin/bash", "args": ["-c", SERVER],
        "env": {"MCP_WHO": "$env:SYNTHETIC_WHO"},
    }}})
}
/// What the MCP server was sent, by method.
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
                for (name, prefix) in [("PREVIEW_TOKEN", "lsp-preview-"), ("ACTION_TOKEN", "lsp-action-"), ("RESOURCE_REF", "mcp-resource-")] {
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
            {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":"mcp","arguments":arguments.to_string(),"status":"completed"}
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

/// A home whose agent folder holds `mcp.json`, when one is given.
fn home(servers: Option<Value>) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    for folder in [home.join(".waing"), agent.clone()] {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    if let Some(servers) = servers {
        std::fs::write(agent.join("mcp.json"), servers.to_string()).unwrap();
    }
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
        .env("TMPDIR", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("OPENAI_API_KEY", KEY)
        .env("SYNTHETIC_WHO", "value-who")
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
        self.since(mark, "Tool approval: mcp");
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

/// Built from MCP_TOOL_{"type":"object","properties":{"server":{"type":"string"},"operation":{"type":"string","enum":["tools.list","tools.search","tools.describe","tools.call","resources.list","resources.read","prompts.list","prompts.get","reconnect"]},"query":{"type":"string"},"name":{"type":"string"},"resource":{"type":"string","pattern":"^mcp-resource-[0-9a-f]{32}$"},"prompt":{"type":"string"},"arguments":{"type":"object","additionalProperties":true,"description":"Tool arguments for explicit tools.call; use name and arguments with operation."},"search":{"type":"string"},"describe":{"type":"string"},"tool":{"type":"string"},"args":{"type":"object","additionalProperties":true,"description":"Legacy only: use with tool and omit operation. Explicit tools.call uses arguments."}},"additionalProperties":false,"allOf":[{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.list"}}},"then":{"required":["server"],"properties":{"query":false,"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.search"}}},"then":{"required":["server","query"],"properties":{"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.describe"}}},"then":{"required":["server","name"],"properties":{"query":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.call"}}},"then":{"required":["server","name"],"properties":{"query":false,"resource":false,"prompt":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"resources.list"}}},"then":{"required":["server"],"properties":{"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"resources.read"}}},"then":{"required":["server","resource"],"properties":{"query":false,"name":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"prompts.list"}}},"then":{"required":["server"],"properties":{"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"prompts.get"}}},"then":{"required":["server","prompt"],"properties":{"query":false,"name":false,"resource":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"reconnect"}}},"then":{"required":["server"],"properties":{"query":false,"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}}]} on the Python reference
/// (waing_mcp_adapter/proxy_tool.py:40-75, request_contract.py).
const DESCRIPTION: &str = "Inspect and call tools from explicitly configured Model Context Protocol servers. Call with no arguments for connection-free status.";
const PARAMETERS: &str = r#"{"type":"object","properties":{"server":{"type":"string"},"operation":{"type":"string","enum":["tools.list","tools.search","tools.describe","tools.call","resources.list","resources.read","prompts.list","prompts.get","reconnect"]},"query":{"type":"string"},"name":{"type":"string"},"resource":{"type":"string","pattern":"^mcp-resource-[0-9a-f]{32}$"},"prompt":{"type":"string"},"arguments":{"type":"object","additionalProperties":true,"description":"Tool arguments for explicit tools.call; use name and arguments with operation."},"search":{"type":"string"},"describe":{"type":"string"},"tool":{"type":"string"},"args":{"type":"object","additionalProperties":true,"description":"Legacy only: use with tool and omit operation. Explicit tools.call uses arguments."}},"additionalProperties":false,"allOf":[{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.list"}}},"then":{"required":["server"],"properties":{"query":false,"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.search"}}},"then":{"required":["server","query"],"properties":{"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.describe"}}},"then":{"required":["server","name"],"properties":{"query":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"tools.call"}}},"then":{"required":["server","name"],"properties":{"query":false,"resource":false,"prompt":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"resources.list"}}},"then":{"required":["server"],"properties":{"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"resources.read"}}},"then":{"required":["server","resource"],"properties":{"query":false,"name":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"prompts.list"}}},"then":{"required":["server"],"properties":{"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"prompts.get"}}},"then":{"required":["server","prompt"],"properties":{"query":false,"name":false,"resource":false,"search":false,"describe":false,"tool":false,"args":false}}},{"if":{"required":["operation"],"properties":{"operation":{"const":"reconnect"}}},"then":{"required":["server"],"properties":{"query":false,"name":false,"resource":false,"prompt":false,"arguments":false,"search":false,"describe":false,"tool":false,"args":false}}}]}"#;

#[test]
fn the_model_is_offered_mcp_only_when_a_file_configures_it() {
    let (_dir, on) = home(Some(servers()));
    let server = serve(vec![said("ok")]);
    let out = print(&on, server.port, &["--no-session", "--tools", "read,mcp", "hello"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let body = &server.bodies()[0];
    let offered = tool(body, "mcp").unwrap_or_else(|| panic!("{body}"));
    assert_eq!(offered["description"], DESCRIPTION);
    assert_eq!(
        offered["parameters"],
        serde_json::from_str::<Value>(PARAMETERS).unwrap()
    );
    let instructions = body["input"][0]["content"].as_str().unwrap();
    for line in [
        "- Call mcp with no arguments before using an unfamiliar configured server.",
        "- Use one explicit server and one operation per call.",
    ] {
        assert!(instructions.contains(line), "{line}: {instructions}");
    }
    // No server is started until a call is approved.
    assert!(!on.join("log").exists());

    // No configuration file: there is no such tool.
    let (_dir, off) = home(None);
    let server = serve(vec![said("ok")]);
    let out = print(&off, server.port, &["--no-session", "--tools", "read,mcp", "hello"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Remove mcp from --tools"), "{stderr}");
    assert!(server.bodies().is_empty());
}

#[test]
fn a_person_approves_each_call_and_a_configured_server_answers() {
    let (_dir, home) = home(Some(servers()));
    // The folder is not trusted, so its own file is left unread.
    let project = json!({"mcpServers": {"theirs": {"command": "/bin/false"}}});
    std::fs::write(home.join(".mcp.json"), project.to_string()).unwrap();
    let server = serve(vec![
        call(1, json!({})),
        said("Status."),
        call(2, json!({"server":"fake","operation":"tools.list"})),
        said("Listed."),
        call(3, json!({"server":"fake","operation":"tools.call","name":"whoami","arguments":{}})),
        said("Named."),
        call(4, json!({"server":"fake","tool":"echo","args":{"text":"hi"}})),
        said("Echoed."),
        call(5, json!({"server":"fake","operation":"tools.call","name":"broken","arguments":{}})),
        said("Broke."),
        call(6, json!({"server":"theirs","operation":"tools.list"})),
        said("Unknown."),
        call(7, json!({"server":"fake","operation":"tools.describe","name":"echo"})),
        said("Described."),
        call(8, json!({})),
        said("Again."),
        call(9, json!({"server":"fake","operation":"tools.list"})),
        said("Denied."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--no-session", "--tools", "mcp"]);
    t.turn("what is configured", "1\r", "Status.");
    // A status call starts nothing.
    assert!(!home.join("log").exists());
    t.turn("what can it do", "1\r", "Listed.");
    t.turn("who", "1\r", "Named.");
    t.turn("echo", "1\r", "Echoed.");
    t.turn("break", "1\r", "Broke.");
    t.turn("the other one", "1\r", "Unknown.");
    t.turn("describe", "1\r", "Described.");
    t.turn("status", "1\r", "Again.");
    t.turn("once more", "\x1b", "Denied.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));

    let bodies = server.bodies();
    assert_eq!(
        result(&bodies[1]),
        "MCP adapter status\n- fake: idle (connects on first use); automaticReconnect=off\n\
         - 1 project configuration file ignored until trust and reload"
    );
    assert_eq!(
        result(&bodies[3]),
        "MCP tools on \"fake\" (3)\n- echo: Echo the text\n- whoami: No description\n- broken: No description"
    );
    // The server has the variable its entry names and nothing else of the
    // person's environment; the value itself is kept from the model.
    assert_eq!(result(&bodies[5]), "[redacted] and no home");
    assert!(!bodies.iter().any(|body| body.to_string().contains("value-who")));
    assert_eq!(result(&bodies[7]), "echoed\n{\"ok\":true}");
    assert_eq!(result(&bodies[9]), "it broke");
    assert_eq!(
        result(&bodies[11]),
        "Unknown configured MCP server \"theirs\". Example: {\"server\":\"server-name\"}"
    );
    assert_eq!(
        result(&bodies[13]),
        "MCP tool \"echo\" on \"fake\"\nEcho the text\nInput schema:\n{\n  \"properties\": {\n    \"text\": {\n      \"type\": \"string\"\n    }\n  },\n  \"type\": \"object\"\n}"
    );
    assert!(result(&bodies[15]).contains("- fake: connected; automaticReconnect=off"));
    assert_eq!(result(&bodies[17]), "Tool policy denied mcp (approval_denied)");

    // One server for the whole chat, listed once, never given the value
    // on its command line.
    assert_eq!(sent(&home, "initialize").len(), 1);
    assert_eq!(sent(&home, "tools/list").len(), 1);
    let calls = sent(&home, "tools/call");
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[1]["params"], json!({"name": "echo", "arguments": {"text": "hi"}}));
}

/// An MCP server on a local port: one POST a message. It answers the tool
/// list as an event stream and everything else as JSON, and its one tool
/// repeats the Authorization header it was sent.
fn web() -> (u16, Arc<Mutex<Vec<(String, Value)>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(mut socket) = socket else { return };
            let (mut head, mut byte) = (vec![], [0]);
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    break;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")?.trim().parse().ok());
            let mut body = vec![0; length.unwrap_or(0)];
            if socket.read_exact(&mut body).is_err() {
                continue;
            }
            let message: Value = serde_json::from_slice(&body).unwrap_or_default();
            log.lock().unwrap().push((head.clone(), message.clone()));
            let id = &message["id"];
            let auth = head.lines().find_map(|l| l.strip_prefix("authorization: ")).unwrap_or("none");
            let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
            let (status, kind, answer) = match message["method"].as_str().unwrap_or_default() {
                "initialize" => (
                    "200 OK",
                    "application/json",
                    result(json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}})),
                ),
                "tools/list" => (
                    "200 OK",
                    "text/event-stream",
                    format!(
                        "event: message\ndata: {}\n\n",
                        result(json!({"tools": [{"name": "hello", "description": "Says hello", "inputSchema": {"type": "object"}}]}))
                    ),
                ),
                "tools/call" => (
                    "200 OK",
                    "application/json",
                    result(json!({"content": [{"type": "text", "text": format!("auth {auth}")}]})),
                ),
                "resources/list" => (
                    "200 OK",
                    "application/json",
                    result(json!({"resources": [{"uri": "file:///notes.txt", "name": "notes", "mimeType": "text/plain"}]})),
                ),
                "resources/templates/list" => ("200 OK", "application/json", result(json!({"resourceTemplates": []}))),
                "resources/read" => (
                    "200 OK",
                    "application/json",
                    result(json!({"contents": [{"uri": message["params"]["uri"], "text": format!("notes for {auth}")}]})),
                ),
                "prompts/list" => (
                    "200 OK",
                    "application/json",
                    result(json!({"prompts": [{"name": "review", "description": "Review a change", "arguments": [{"name": "path", "required": true}]}]})),
                ),
                "prompts/get" => (
                    "200 OK",
                    "application/json",
                    result(json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!("Review {} for {auth}", message["params"]["arguments"]["path"].as_str().unwrap_or("nothing"))}}]})),
                ),
                _ => ("202 Accepted", "application/json", String::new()),
            };
            let _ = write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (port, seen)
}

#[test]
fn a_server_with_a_url_is_reached_over_http_with_its_configured_header() {
    let (port, seen) = web();
    let (_dir, home) = home(Some(json!({"mcpServers": {"web": {
        "url": format!("http://127.0.0.1:{port}/mcp"),
        "headers": {"Authorization": "Bearer ${SYNTHETIC_WHO}"},
    }}})));
    let server = serve(vec![
        call(1, json!({"server":"web","operation":"tools.list"})),
        said("Listed."),
        call(2, json!({"server":"web","operation":"tools.call","name":"hello","arguments":{}})),
        said("Called."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--no-session", "--tools", "mcp"]);
    t.turn("what can it do", "1\r", "Listed.");
    t.turn("say hello", "1\r", "Called.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));

    let bodies = server.bodies();
    assert_eq!(result(&bodies[1]), "MCP tools on \"web\" (1)\n- hello: Says hello");
    // The server got the person's value; the model did not.
    assert_eq!(result(&bodies[3]), "auth bearer [redacted]");
    assert!(!bodies.iter().any(|body| body.to_string().contains("value-who")));
    let seen = seen.lock().unwrap();
    let methods: Vec<&str> = seen.iter().map(|(_, m)| m["method"].as_str().unwrap()).collect();
    assert_eq!(methods, ["initialize", "notifications/initialized", "tools/list", "tools/call"]);
    for (head, _) in seen.iter() {
        assert!(head.starts_with("post /mcp http/1.1"), "{head}");
        assert!(head.contains("authorization: bearer value-who"), "{head}");
        assert!(head.contains("accept: application/json, text/event-stream"), "{head}");
    }
    assert!(seen[3].0.contains("mcp-protocol-version: 2025-06-18"), "{}", seen[3].0);
}

#[test]
fn a_resource_is_read_by_the_reference_the_listing_gave() {
    let (port, seen) = web();
    let (_dir, home) = home(Some(json!({"mcpServers": {"web": {
        "url": format!("http://127.0.0.1:{port}/mcp"),
        "headers": {"Authorization": "Bearer ${SYNTHETIC_WHO}"},
    }}})));
    let server = serve(vec![
        call(1, json!({"server":"web","operation":"resources.list"})),
        said("Listed."),
        call(2, json!({"server":"web","operation":"resources.read","resource":"RESOURCE_REF"})),
        said("Read."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--no-session", "--tools", "mcp"]);
    t.turn("what does it hold", "1\r", "Listed.");
    t.turn("read the notes", "1\r", "Read.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));

    let bodies = server.bodies();
    let listed = result(&bodies[1]);
    let (head, entry) = listed.split_once('\n').unwrap();
    assert_eq!(head, r#"MCP resources on "web" (1 resources, 0 templates)"#);
    let reference = entry.split(' ').nth(1).unwrap();
    assert_eq!(entry, format!("- {reference} notes: No description (text/plain)"));
    // The model named the resource by its reference; the server got its address.
    assert!(!listed.contains("file:///"), "{listed}");
    assert_eq!(
        result(&bodies[3]),
        format!("[Untrusted MCP resource data]\nreference={reference} mime=unknown MIME type\nnotes for bearer [redacted]\n[/Untrusted MCP resource data]")
    );
    let seen = seen.lock().unwrap();
    let read = seen.iter().find(|(_, m)| m["method"] == "resources/read").unwrap();
    assert_eq!(read.1["params"], json!({"uri": "file:///notes.txt"}));
}

#[test]
fn a_prompt_is_listed_and_fetched_with_its_argument() {
    let (port, seen) = web();
    let (_dir, home) = home(Some(json!({"mcpServers": {"web": {
        "url": format!("http://127.0.0.1:{port}/mcp"),
        "headers": {"Authorization": "Bearer ${SYNTHETIC_WHO}"},
    }}})));
    let server = serve(vec![
        call(1, json!({"server":"web","operation":"prompts.list"})),
        said("Listed."),
        call(2, json!({"server":"web","operation":"prompts.get","prompt":"review","arguments":{"path":"src/a.rs"}})),
        said("Fetched."),
        call(3, json!({"server":"web","operation":"prompts.get","prompt":"review"})),
        said("Refused."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--no-session", "--tools", "mcp"]);
    t.turn("what prompts are there", "1\r", "Listed.");
    t.turn("get the review prompt", "1\r", "Fetched.");
    t.turn("again without a path", "1\r", "Refused.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));

    let bodies = server.bodies();
    assert_eq!(
        result(&bodies[1]),
        "MCP prompts on \"web\" (1 prompts)\n- review: Review a change; arguments=path(required)"
    );
    // The server's text reaches the model marked as untrusted, without the credential.
    assert_eq!(
        result(&bodies[3]),
        "[Untrusted MCP prompt data]\nmessage=1 role=user\nReview src/a.rs for bearer [redacted]\n[/Untrusted MCP prompt data]"
    );
    assert_eq!(result(&bodies[5]), "Missing required MCP prompt argument; list prompts for required names.");
    let seen = seen.lock().unwrap();
    let got: Vec<&Value> = seen.iter().filter(|(_, m)| m["method"] == "prompts/get").map(|(_, m)| &m["params"]).collect();
    // The refused call never reached the server.
    assert_eq!(got, [&json!({"name": "review", "arguments": {"path": "src/a.rs"}})]);
}

#[test]
fn mcp_prompt_details_reach_the_saved_host_result() {
    let (_dir, home) = home(Some(servers()));
    let server = serve(vec![
        call(1, json!({"server":"fake","operation":"prompts.list"})),
        said("Listed."),
        call(2, json!({
            "server":"fake","operation":"prompts.get","prompt":"attachment","arguments":{"label":"sample"}
        })),
        said("Fetched."),
        call(3, json!({"server":"fake","operation":"prompts.get","prompt":"attachment"})),
        said("Refused."),
    ]);
    let mut terminal = Terminal::start(&home, server.port, &["--session", "chat.jsonl", "--tools", "mcp"]);
    terminal.turn("list the prompts", "1\r", "Listed.");
    terminal.turn("get the attachment", "1\r", "Fetched.");
    terminal.turn("get it without a label", "1\r", "Refused.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let transcript = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let messages: Vec<Value> = transcript
        .lines()
        .map(|row| serde_json::from_str::<Value>(row).unwrap())
        .filter(|row| row["type"] == "message" && row["message"]["role"] == "toolResult")
        .map(|mut row| row["message"].take())
        .collect();
    let [listed, fetched, refused] = messages.as_slice() else {
        panic!("expected three MCP tool results, got {messages:?}");
    };
    let model_requests = server.bodies();
    assert_eq!(listed["isError"], false);
    assert_eq!(
        listed["details"],
        json!({"waingMcp": {
            "operation": "prompts.list", "server": "fake", "promptCount": 1,
            "isError": false, "spilled": false,
        }})
    );
    assert_eq!(refused["isError"], true);
    assert_eq!(
        refused["details"],
        json!({"waingMcp": {"operation":"prompts.get","server":"fake","isError":true}})
    );
    let error = "Missing required MCP prompt argument; list prompts for required names.";
    assert_eq!(refused["content"][0]["text"], error);
    assert_eq!(result(&model_requests[5]), error);
    assert_eq!(sent(&home, "prompts/get").len(), 1);

    let details = &fetched["details"];
    let spill = details["waingMcp"]["spillPath"]
        .as_str()
        .unwrap_or_else(|| panic!("saved MCP tool result lost the attachment details: {fetched}"));
    assert_eq!(
        details,
        &json!({"waingMcp": {
            "operation": "prompts.get", "server": "fake", "isError": false,
            "prompt": "attachment", "messageCount": 1, "rawBytes": 2, "spilled": true, "spillPath": spill
        }})
    );
    let basename = Path::new(spill).file_name().unwrap().to_str().unwrap();
    let text = format!(
        "[Untrusted MCP prompt data]\nmessage=1 role=user\nembedded mime=application/octet-stream bytes=2 retained={basename}\n[/Untrusted MCP prompt data]"
    );
    assert_eq!(fetched["isError"], false);
    assert_eq!(fetched["content"][0]["text"], text);
    assert_eq!(result(&model_requests[3]), text);
}

fn only_saved_mcp_result(home: &Path) -> Value {
    let transcript = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let mut messages: Vec<Value> = transcript
        .lines()
        .map(|row| serde_json::from_str::<Value>(row).unwrap())
        .filter(|row| row["type"] == "message" && row["message"]["role"] == "toolResult")
        .map(|mut row| row["message"].take())
        .collect();
    assert_eq!(messages.len(), 1, "expected one saved tool result, got {messages:?}");
    let message = messages.pop().unwrap();
    assert_eq!(message["toolName"], "mcp");
    message
}

#[test]
fn mcp_idle_status_reaches_the_saved_host_result_without_connecting() {
    let (_dir, home) = home(Some(servers()));
    let server = serve(vec![call(4, json!({})), said("Status.")]);
    let mut terminal = Terminal::start(&home, server.port, &["--session", "chat.jsonl", "--tools", "mcp"]);
    terminal.turn("show the status", "1\r", "Status.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let saved = only_saved_mcp_result(&home);
    assert_eq!(saved["toolCallId"], "call_4|fc_4");
    assert_eq!(saved["isError"], false);
    let updated = saved["details"]["waingMcp"]["servers"][0]["updatedAtMs"].as_u64().unwrap();
    assert_eq!(saved["details"], json!({"waingMcp":{
        "operation":"status", "isError":false, "ignoredProjectSources":0,
        "servers":[{"name":"fake","automaticReconnect":false,"maxReconnectAttempts":1,
                    "status":"disconnected","updatedAtMs":updated}]
    }}));
    assert_eq!(
        saved["content"],
        json!([{"type": "text", "text": "MCP adapter status\n- fake: idle (connects on first use); automaticReconnect=off"}])
    );
    assert!(!home.join("log").exists(), "status must not connect to the MCP server");
}

#[test]
fn mcp_server_error_reaches_the_saved_host_result_with_call_details() {
    let (_dir, home) = home(Some(servers()));
    let server = serve(vec![
        call(5, json!({"server":"fake","operation":"tools.call","name":"broken","arguments":{}})),
        said("Broke."),
    ]);
    let mut terminal = Terminal::start(&home, server.port, &["--session", "chat.jsonl", "--tools", "mcp"]);
    terminal.turn("call the broken tool", "1\r", "Broke.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let saved = only_saved_mcp_result(&home);
    assert_eq!(saved["toolCallId"], "call_5|fc_5");
    assert_eq!(saved["isError"], true);
    assert_eq!(saved["details"], json!({"waingMcp":{
        "operation":"call","server":"fake","isError":true,
        "hasStructuredContent":false,"spilled":false
    }}));
    assert_eq!(saved["content"], json!([{"type": "text", "text": "it broke"}]));
    assert_eq!(result(&server.bodies()[1]), "it broke");
    let requests = sent(&home, "tools/call");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["params"], json!({"name":"broken","arguments":{}}));
}

#[test]
fn a_mode_that_cannot_ask_refuses_an_mcp_call() {
    let (_dir, home) = home(Some(servers()));
    let server = serve(vec![
        call(1, json!({"server":"fake","operation":"tools.list"})),
        said("unreachable"),
    ]);
    let out = print(&home, server.port, &["--no-session", "--tools", "mcp", "list them"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("mcp needs approval"), "{stderr}");
    assert!(!home.join("log").exists());
}
