#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
//! The six subagent tools in a chat (26.14): offered when `--tools` names
//! them, working only in a turn whose prompt asks for delegation, `spawn`
//! only after a person approved it, and the child run with the chat's model
//! and the reading tools. End to end through the program against a local
//! fake OpenAI server; the harness is the one of `chat_controls.rs`.
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    os::fd::FromRawFd,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[path = "subagents/steering.rs"]
mod steering;

const LIVE: [&str; 5] = ["--provider", "openai", "--model", "gpt-5.4", "--approve"];
/// Not a credential. The loopback client never sends it anywhere.
const KEY: &str = "synthetic-key-for-tests-0123456789";

fn bin() -> PathBuf {
    std::env::var_os("WAING_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into())
}

/// A fake OpenAI Responses server. Each request gets the next reply.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
}
fn serve(replies: Vec<Vec<Value>>) -> Server {
    scripted(replies, |_, _, _| {})
}
fn scripted(
    replies: Vec<Vec<Value>>,
    update: impl Fn(usize, &Value, &mut Vec<Value>) + Send + 'static,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(vec![]));
    let b = bodies.clone();
    std::thread::spawn(move || {
        for (index, mut frames) in replies.into_iter().enumerate() {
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
            let request = serde_json::from_slice(&body).unwrap();
            update(index, &request, &mut frames);
            b.lock().unwrap().push(request);
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            // No frames: a provider that never answers.
            if frames.is_empty() {
                std::thread::sleep(Duration::from_secs(60));
            }
            for f in frames {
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
    fn wait(&self, count: usize) {
        let end = Instant::now() + Duration::from_secs(15);
        while self.bodies.lock().unwrap().len() < count {
            assert!(Instant::now() < end, "requests: {:?}", self.bodies());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
fn said(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ]
}
fn call(name: &str, arguments: Value) -> Vec<Value> {
    call_as(1, name, arguments)
}
/// A call with its own ID: a chat refuses an ID it has already run.
fn call_as(n: u32, name: &str, arguments: Value) -> Vec<Value> {
    vec![
        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
            {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":name,"arguments":arguments.to_string(),"status":"completed"}
        ]}}),
    ]
}
/// The latest tool result the model was sent.
fn result(body: &Value) -> Value {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|i| i["type"] == "function_call_output")
        .unwrap_or_else(|| panic!("no result in {body}"))["output"]
        .clone()
}

fn command(home: &Path, dir: &Path, port: u16, args: &[&str]) -> Command {
    let mut c = Command::new(bin());
    c.args(LIVE)
        .args(args)
        .env_clear()
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("OPENAI_API_KEY", KEY)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(dir);
    c
}
fn run_in(home: &Path, dir: &Path, port: u16, args: &[&str], input: &str) -> Output {
    let mut child = command(home, dir, port, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
fn run(home: &Path, port: u16, args: &[&str], input: &str) -> Output {
    run_in(home, home, port, args, input)
}
fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}
/// The folder of saved chats for `folder`, as the program names it.
struct Terminal {
    child: Child,
    master: File,
    seen: Arc<Mutex<Vec<u8>>>,
}
impl Terminal {
    fn start(home: &Path, port: u16, args: &[&str]) -> Self {
        Self::with_command(command(home, home, port, args))
    }
    fn with_command(mut command: Command) -> Self {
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
        let child = command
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
        t.wait("prompt", |t| t.text().contains("waing>"));
        t
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }
    fn wait(&self, what: &str, ready: impl Fn(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !ready(self) {
            assert!(Instant::now() < end, "{what}: {:?}", self.text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn shows(&self, text: &str) {
        self.wait(text, |t| t.text().contains(text));
    }
    /// Wait for a panel, then for longer than its input drain.
    fn panel(&self, title: &str) {
        self.shows(title);
        std::thread::sleep(Duration::from_millis(400));
    }
    /// How much has been shown so far.
    fn mark(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
    /// Wait for a panel drawn after `mark`, then for its input drain.
    fn panel_since(&self, mark: usize, title: &str) {
        self.wait(title, |t| {
            String::from_utf8_lossy(&t.seen.lock().unwrap()[mark..]).contains(title)
        });
        std::thread::sleep(Duration::from_millis(400));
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
            assert!(Instant::now() < end, "still running: {:?}", self.text());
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


const SIX: &str = "spawn_subagent,wait_subagent,list_subagents,get_subagent_result,expand_subagent_result,cancel_subagent";

fn names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_six_tools_are_offered_with_the_reference_descriptions() {
    let (_dir, home) = home();
    let server = serve(vec![said("Hello.")]);
    let tools = format!("read,{SIX}");
    let out = run(&home, server.port, &["--tools", &tools, "--no-session", "hello"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let body = &server.bodies()[0];
    let mut expected = vec!["read".to_owned()];
    expected.extend(SIX.split(',').map(String::from));
    assert_eq!(names(body), expected);
    let spawn = &body["tools"][1];
    assert!(
        spawn["description"]
            .as_str()
            .unwrap()
            .starts_with("Spawn a delegated child coding agent for a bounded task."),
        "{spawn}"
    );
    assert_eq!(spawn["parameters"]["required"], json!(["role", "goal"]));
}

#[test]
fn a_turn_that_rejects_delegation_cannot_use_the_tools_and_any_other_can() {
    for (prompt, expected) in [
        // The turn's list is without them, and the answer names what is left.
        ("review it without subagents", "Tool list_subagents not found. Available tools: read"),
        ("Do NOT use\n subagents here", "Tool list_subagents not found. Available tools: read"),
        // The reference leaves the named tools on in a turn that says nothing.
        ("read the note", "No subagents have been spawned in this session."),
    ] {
        let (_dir, home) = home();
        let server = serve(vec![call("list_subagents", json!({})), said("Done.")]);
        let tools = format!("read,{SIX}");
        let out = run(&home, server.port, &["--tools", &tools, "--no-session", prompt], "");
        assert_eq!(result(&server.bodies()[1]), expected, "{prompt}");
        assert_eq!(out.status.code(), Some(0), "{prompt}: {out:?}");
    }
}

#[test]
fn a_turn_that_asked_reads_its_subagents_but_cannot_spawn_without_a_person() {
    let (_dir, home) = home();
    let server = serve(vec![
        call_as(1, "list_subagents", json!({})),
        call_as(2, "spawn_subagent", json!({"role":"reviewer","goal":"Read note.txt"})),
        said("I could not delegate."),
    ]);
    let tools = format!("read,{SIX}");
    let out = run(
        &home,
        server.port,
        &["--tools", &tools, "--no-session", "use a subagent for this"],
        "",
    );
    let bodies = server.bodies();
    assert_eq!(result(&bodies[1]), "No subagents have been spawned in this session.");
    assert_eq!(
        result(&bodies[2]),
        "Tool policy denied spawn_subagent (approval_unavailable)"
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    // No child was started: the only requests are the parent's three.
    assert_eq!(bodies.len(), 3);
}

#[test]
fn an_approved_spawn_runs_a_child_that_reads_and_reports_back() {
    let (_dir, home) = home();
    std::fs::write(home.join("note.txt"), "the flower is a tulip\n").unwrap();
    let server = serve(vec![
        // The parent delegates; a person approves.
        call_as(1, "spawn_subagent", json!({"role":"Reviewer","goal":"Read note.txt and name the flower","contextPack":"Only that file."})),
        // The child, on the same model: reads, then answers.
        call_as(2, "read", json!({"path":"note.txt"})),
        said("The flower is a tulip."),
        // The parent, with the child's result.
        said("The child found a tulip."),
        // A turn that rejects delegation: the tools are gone.
        call_as(3, "list_subagents", json!({})),
        said("No tools."),
        // Any later turn sees the finished child.
        call_as(4, "list_subagents", json!({})),
        said("Listed."),
    ]);
    // The parent has no reading tool of its own; a child reads all the same.
    let tools = format!("write,{SIX}");
    let mut t = Terminal::start(&home, server.port, &["--tools", &tools, "--no-session"]);
    t.press("delegate the note to a reviewer agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("The child found a tulip.");
    t.press("now without subagents\r");
    t.shows("No tools.");
    t.press("what did it find\r");
    t.shows("Listed.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    // The child was given the goal and the context, and the reference's
    // child tools that this build has, in its order (`subagents.py:50`).
    let child = bodies[1].to_string();
    assert!(child.contains("Read note.txt and name the flower"), "{child}");
    assert!(child.contains("Only that file."), "{child}");
    let given = ["read", "grep", "find", "ls", "bash", "edit", "write"];
    assert_eq!(names(&bodies[1]), given);
    assert_eq!(names(&bodies[2]), given);
    // The parent reads the child's answer under its task id.
    let reported = result(&bodies[3]);
    let reported = reported.as_str().unwrap();
    assert!(reported.contains("subagent-1"), "{reported}");
    assert!(reported.contains("role: Reviewer"), "{reported}");
    assert!(reported.contains("status: completed"), "{reported}");
    assert!(reported.contains("The flower is a tulip."), "{reported}");
    assert!(
        result(&bodies[5]).as_str().unwrap().contains("Tool list_subagents not found"),
        "{}",
        result(&bodies[5])
    );
    let listed = result(&bodies[7]);
    assert!(listed.as_str().unwrap().contains("subagent-1"), "{listed}");
    assert!(listed.as_str().unwrap().contains("completed"), "{listed}");
}

/// The tool result a request carries for one call.
fn result_of(bodies: &[Value], call: &str) -> Value {
    bodies
        .iter()
        .flat_map(|body| body["input"].as_array().unwrap())
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .unwrap_or_else(|| panic!("no result of {call} in {bodies:?}"))["output"]
        .clone()
}

/// `wait=false` through the program (WP10b-29): the parent's turn goes on
/// while the child runs, and a later turn waits for it by its id.
#[test]
fn a_child_spawned_in_the_background_is_waited_for_in_a_later_turn() {
    let (_dir, home) = home();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"reviewer","goal":"Name the flower","wait":false})),
        // The child's answer and the end of the parent's turn, in either order.
        said("OK."),
        said("OK."),
        call_as(2, "wait_subagent", json!({"taskId":"subagent-1"})),
        said("Waited."),
    ]);
    let tools = format!("read,{SIX}");
    let mut t = Terminal::start(&home, server.port, &["--tools", &tools, "--no-session"]);
    t.press("delegate this to a reviewer agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("OK.");
    // Both the child and the parent have been answered.
    server.wait(3);
    std::thread::sleep(Duration::from_millis(300));
    t.press("what did it say\r");
    t.shows("Waited.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    let spawned = result_of(&bodies, "call_1");
    let spawned = spawned.as_str().unwrap();
    assert!(spawned.starts_with("Spawned subagent subagent-1\n"), "{spawned}");
    let waited = result_of(&bodies, "call_2");
    let waited = waited.as_str().unwrap();
    assert!(waited.starts_with("Subagent subagent-1\n"), "{waited}");
    assert!(waited.contains("status: completed") && waited.contains("OK."), "{waited}");
}

/// `cancel_subagent` is asked about before it runs (WP10b-29): the
/// reference gives it the execute effect (`session_subagents.py:296-302`).
#[test]
fn cancelling_a_child_asks_a_person_first() {
    let (_dir, home) = home();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"reviewer","goal":"Name the flower"})),
        said("A tulip."),
        call_as(2, "cancel_subagent", json!({"taskId":"subagent-1"})),
        call_as(3, "cancel_subagent", json!({"taskId":"subagent-1","reason":"Not needed"})),
        said("Nothing to cancel."),
    ]);
    let tools = format!("read,{SIX}");
    let mut t = Terminal::start(&home, server.port, &["--tools", &tools, "--no-session"]);
    t.press("delegate this to a reviewer agent, then cancel it\r");
    t.panel("Tool approval: spawn_subagent");
    let mark = t.mark();
    t.press("1\r");
    t.panel_since(mark, "Tool approval: cancel_subagent");
    assert!(t.text().contains("Effects: execute"), "{}", t.text());
    let mark = t.mark();
    t.press("3\r");
    t.panel_since(mark, "Tool approval: cancel_subagent");
    t.press("1\r");
    t.shows("Nothing to cancel.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(
        result_of(&bodies, "call_2"),
        "Tool policy denied cancel_subagent (approval_denied)"
    );
    let cancelled = result_of(&bodies, "call_3");
    assert!(
        cancelled
            .as_str()
            .unwrap()
            .starts_with("Cancel skipped: subagent subagent-1 is already completed."),
        "{cancelled}"
    );
}

/// A child's tool with an effect is asked about in the parent's panel, with
/// the reference's line naming the child, and runs once approved
/// (`session_subagents.py:601-604`, `tui/interactive_tool_approval.py:28-49`,
/// `:247-249`).
#[test]
fn a_child_writes_a_file_after_the_person_approves_it_in_the_parents_panel() {
    let (_dir, home) = home();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"reviewer","goal":"Write the flower into out.txt"})),
        // The child writes; a person approves in the parent's panel.
        call_as(2, "write", json!({"path":"out.txt","content":"tulip\n"})),
        said("Written."),
        said("The child wrote it."),
    ]);
    let tools = format!("read,{SIX}");
    let mut t = Terminal::start(&home, server.port, &["--tools", &tools, "--no-session"]);
    t.press("delegate the writing to a reviewer agent\r");
    t.panel("Tool approval: spawn_subagent");
    assert!(!t.text().contains("Child:"), "the parent's own question names no child: {}", t.text());
    let mark = t.mark();
    t.press("1\r");
    t.panel_since(mark, "Tool approval: write");
    let shown = t.text();
    // Between the effects and the context, as the reference lays it out.
    assert!(shown.contains("Effects: write"), "{shown}");
    assert!(shown.contains("Child: reviewer (subagent-1)"), "{shown}");
    assert!(!home.join("out.txt").exists(), "nothing is written before the answer");
    t.press("1\r");
    t.shows("The child wrote it.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    assert_eq!(std::fs::read_to_string(home.join("out.txt")).unwrap(), "tulip\n");
    let bodies = server.bodies();
    // The reference's child tools, in its order (`subagents.py:50`), without
    // `process` and `tmux` until a child can own them.
    assert_eq!(names(&bodies[1]), ["read", "grep", "find", "ls", "bash", "edit", "write"]);
    let told = result(&bodies[2]).to_string();
    assert!(!told.contains("denied"), "{told}");
    let reported = result(&bodies[3]);
    assert!(reported.as_str().unwrap().contains("status: completed"), "{reported}");
}

/// A denial reaches the child as the policy's refusal; nothing is written
/// and the child goes on.
#[test]
fn a_denied_child_tool_runs_nothing_and_the_child_is_told() {
    for keys in ["3\r", "\x1b"] {
        let (_dir, home) = home();
        let server = serve(vec![
            call_as(1, "spawn_subagent", json!({"role":"reviewer","goal":"Write the flower into out.txt"})),
            call_as(2, "write", json!({"path":"out.txt","content":"tulip\n"})),
            said("I could not write."),
            said("The child was refused."),
        ]);
        let tools = format!("read,{SIX}");
        let mut t = Terminal::start(&home, server.port, &["--tools", &tools, "--no-session"]);
        t.press("delegate the writing to a reviewer agent\r");
        t.panel("Tool approval: spawn_subagent");
        let mark = t.mark();
        t.press("1\r");
        t.panel_since(mark, "Tool approval: write");
        t.press(keys);
        t.shows("The child was refused.");
        t.press("/exit\r");
        assert_eq!(t.finish(), Some(0));
        assert!(!home.join("out.txt").exists(), "{keys:?}");
        let bodies = server.bodies();
        assert_eq!(result(&bodies[2]), "Tool policy denied write (approval_denied)", "{keys:?}");
        let reported = result(&bodies[3]);
        let reported = reported.as_str().unwrap();
        assert!(reported.contains("I could not write."), "{reported}");
    }
}

/// Two children that ask at the same time are answered one after the other,
/// in the one panel, and neither question is lost: the reference's broker
/// queues its requests and shows one at a time
/// (`tui/interactive_tool_approval.py:58`, `:132`, `:167-181`).
#[test]
fn two_children_asking_at_once_are_each_asked_in_turn() {
    let (_dir, home) = home();
    let two = json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[
        {"type":"function_call","id":"fc_1","call_id":"call_1","name":"spawn_subagent",
         "arguments":json!({"role":"reviewer","goal":"Write the flower"}).to_string(),"status":"completed"},
        {"type":"function_call","id":"fc_2","call_id":"call_2","name":"spawn_subagent",
         "arguments":json!({"role":"worker","goal":"Write the tree"}).to_string(),"status":"completed"}
    ]}});
    let server = serve(vec![
        vec![two],
        // Whichever child asks first gets the first of these.
        call_as(3, "write", json!({"path":"flower.txt","content":"tulip\n"})),
        call_as(4, "write", json!({"path":"tree.txt","content":"oak\n"})),
        said("Written."),
        said("Written."),
        said("Both wrote."),
    ]);
    let tools = format!("read,{SIX}");
    let mut t = Terminal::start(&home, server.port, &["--tools", &tools, "--no-session"]);
    t.press("delegate the writing to two agents\r");
    // Two questions for the spawns and one for each child's write, in the
    // order they were asked; every one is shown and answered.
    let mut asked = vec![];
    let mut mark = 0;
    for _ in 0..4 {
        t.panel_since(mark, "Tool approval: ");
        let shown = String::from_utf8_lossy(&t.seen.lock().unwrap()[mark..]).into_owned();
        let name = shown.split("Tool approval: ").nth(1).unwrap();
        let name: String = name.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        asked.push(name);
        mark = t.mark();
        t.press("1\r");
    }
    t.shows("Both wrote.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    asked.sort();
    assert_eq!(asked, ["spawn_subagent", "spawn_subagent", "write", "write"]);
    assert_eq!(std::fs::read_to_string(home.join("flower.txt")).unwrap(), "tulip\n");
    assert_eq!(std::fs::read_to_string(home.join("tree.txt")).unwrap(), "oak\n");
}

/// A role that names a loaded skill gives the child that skill's
/// `allowed-tools`, once each in the skill's order
/// (`session_subagents.py:79-92`), and any other role the default list.
#[test]
fn a_role_that_names_a_skill_gives_the_child_the_skills_tools() {
    let (_dir, home) = home();
    let skill = home.join(".waing/agent/skills/fact-checker");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: fact-checker\ndescription: Checks facts in files.\nallowed-tools: [grep, read, grep]\n---\nCheck every fact.\n",
    )
    .unwrap();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"fact-checker","goal":"Check the note"})),
        said("Checked."),
        call_as(2, "spawn_subagent", json!({"role":"reviewer","goal":"Review the note"})),
        said("Reviewed."),
        said("Both done."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", SIX, "--no-session"]);
    t.press("delegate the note to two child agents\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    server.wait(3);
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Both done.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert!(bodies[1].to_string().contains("Check the note"), "{}", bodies[1]);
    assert_eq!(names(&bodies[1]), ["grep", "read"]);
    assert!(bodies[3].to_string().contains("Review the note"), "{}", bodies[3]);
    assert_eq!(names(&bodies[3]), ["read", "grep", "find", "ls", "bash", "edit", "write"]);
}

/// No launch when even a nested optional schema cannot be enforced.
#[test]
fn unsupported_role_schema_is_refused_before_a_child_starts() {
    refuses_schema(json!({"properties":{"answer":{"$ref":"https://example.invalid/schema"}}}));
}

#[test]
fn malformed_role_schema_cannot_fall_back_to_a_plain_child() {
    refuses_schema(json!([]));
}

fn refuses_schema(schema: Value) {
    let (_dir, home) = home();
    let roles = home.join(".waing/agent/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(
        roles.join("auditor.json"),
        json!({"name":"auditor","resultSchema":schema}).to_string(),
    )
    .unwrap();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit the note"})),
        said("It was refused."),
        said("It was refused."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", SIX, "--no-session"]);
    t.press("delegate the note to a child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("It was refused.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    // Two requests, both the parent's: no child asked the model anything.
    assert_eq!(bodies.len(), 2);
    let refused = result(&bodies[1]);
    assert!(
        refused.as_str().unwrap().contains("Unsupported result schema"),
        "{refused}"
    );
}

/// session_subagents.py:569-589 and model_roles.py:94-155. The parent
/// keeps its own binding before, between and after the two child calls.
#[test]
fn delegated_worker_and_reviewer_use_their_own_models() {
    let (_dir, home) = home();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("settings.json"),
        json!({"modelRoles":{"worker":"openai/gpt-5.4-mini:high","reviewer":"openai/gpt-5.4-nano"}}).to_string(),
    )
    .unwrap();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"reader","goal":"Read"})),
        said("Read."),
        call_as(2, "spawn_subagent", json!({"role":"reviewer","goal":"Review"})),
        said("Reviewed."),
        said("Both finished."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", SIX, "--no-session", "--thinking", "low"]);
    t.press("delegate reading and review to two child agents\r");
    t.panel("Tool approval: spawn_subagent");
    let mark = t.mark();
    t.press("1\r");
    server.wait(3);
    t.panel_since(mark, "Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Both finished.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    let models: Vec<_> = bodies.iter().map(|body| body["model"].as_str().unwrap()).collect();
    assert_eq!(models, ["gpt-5.4", "gpt-5.4-mini", "gpt-5.4", "gpt-5.4-nano", "gpt-5.4"]);
    let levels: Vec<_> = bodies.iter().map(|body| body["reasoning"]["effort"].as_str()).collect();
    assert_eq!(levels, ["low", "high", "low", "low", "low"].map(Some));
}


#[test]
fn an_ordinary_auditor_gets_parent_reads_role_context_and_reviewer_model() {
    let (_dir, home) = home();
    let agent = home.join(".waing/agent");
    let roles = agent.join("roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(agent.join("settings.json"), json!({"modelRoles":{"reviewer":"openai/gpt-4.1"}}).to_string()).unwrap();
    std::fs::write(roles.join("guide.txt"), "Audit guidance").unwrap();
    std::fs::write(roles.join("note.txt"), "Context note").unwrap();
    std::fs::write(roles.join("auditor.json"), json!({
        "name":"auditor","allowedTools":["read","write","ls","grep"],
        "allowedEffects":["read"],"modelRole":"reviewer",
        "skills":["guide.txt"],"context":["note.txt"],"defaultTimeoutSeconds":60
    }).to_string()).unwrap();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit the note","contextPack":"Task note"})),
        said("Checked."),
        said("Checked."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", "grep,write,read,spawn_subagent", "--no-session"]);
    t.press("delegate the note to a child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Checked.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    assert_eq!(names(&bodies[1]), ["grep","read"]);
    assert_eq!(bodies[1]["model"], "gpt-4.1");
    let input = bodies[1]["input"].to_string();
    assert!(input.contains(r"Role skill (guide.txt):\nAudit guidance\n\nRole context (note.txt):\nContext note\n\nTask note"), "{input}");
    assert!(result(&bodies[2]).as_str().unwrap().contains("status: completed"));
}

fn typed_auditor(transport: &str) {
    let (_dir, home) = home();
    let roles = home.join(".waing/agent/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("auditor.json"), json!({
        "name":"auditor","allowedTools":[],"resultTransport":transport,
        "resultSchema":{"type":"object","required":["count"],"properties":{"count":{"type":"integer"}}}
    }).to_string()).unwrap();
    let name = "submit_typed_result_8e8560771fbf15d2";
    let envelope = json!({"summary":"Checked","output":{"count":7},"artifacts":[]});
    let mut replies = vec![call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"}))];
    if transport == "tool_call" {
        replies.push(call_as(2, name, json!({"summary":"Wrong","output":{"count":"7"},"artifacts":[]})));
        replies.push(call_as(3, name, envelope));
    } else {
        replies.push(said(&envelope.to_string()));
    }
    replies.push(said("Audit complete."));
    let expected = replies.len();
    let server = serve(replies);
    let mut t = Terminal::start(&home, server.port, &["--tools", "read,spawn_subagent", "--no-session"]);
    t.press("delegate the audit to a child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    server.wait(2);
    let input = server.bodies()[1]["input"].to_string();
    assert!(input.contains(if transport == "tool_call" {
        "Typed result tool contract"
    } else {
        "Typed result contract"
    }));
    t.shows("Audit complete.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), expected);
    if transport == "tool_call" {
        assert_eq!(names(&bodies[1]), [name]);
        assert!(result(&bodies[2]).as_str().unwrap().contains("schema mismatch"));
    } else {
        assert!(bodies[1]["tools"].as_array().is_none_or(Vec::is_empty));
    }
    let parent = bodies.last().unwrap();
    assert!(!names(parent).iter().any(|n| n == name));
    let visible = result(parent);
    let text = visible.as_str().unwrap();
    assert!(text.contains("status: completed") && text.contains("summary: Checked"), "{text}");
    assert!(!text.contains("count"), "{text}");
}

#[test]
fn auditor_final_response_is_validated_before_returning_to_parent() {
    typed_auditor("final_response");
}

#[test]
fn auditor_submission_is_child_only_and_retries_without_coercion() {
    typed_auditor("tool_call");
}

/// A package profile must be dedicated and outside the reserved user tree
/// (packages/provision.rs:107-114). Bind every step to this same profile.
fn installed_profile(home: &Path, port: u16) -> Command {
    let agent = home.join("native");
    let bind = |cmd: &mut Command, pin: Option<&str>| {
        cmd.env("WAING_CODING_AGENT_DIR", &agent);
        if let Some(id) = pin {
            cmd.env("WAING_PACKAGE_PROFILE_ID", id);
        }
    };
    let package = |args: &[&str], pin: Option<&str>| {
        let mut cmd = Command::new(bin());
        cmd.env_clear()
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(home)
            .args(args);
        bind(&mut cmd, pin);
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        if pin.is_none() {
            writeln!(child.stdin.take().unwrap(), "{}", agent.display()).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "package fixture failed at {}", args[0]);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let pin = package(&["package-init"], None);
    assert_eq!(pin.len(), 36);
    package(&["install", "./demo", "--offline"], Some(&pin));
    let mut cmd = command(home, home, port, &["--tools", "grep,write,spawn_subagent", "--no-session"]);
    bind(&mut cmd, Some(&pin));
    cmd
}

#[test]
fn installed_auditor_inherits_only_active_reads_when_tools_are_omitted() {
    let (_dir, home) = home();
    let path = home.join("demo");
    std::fs::create_dir_all(path.join("roles")).unwrap();
    std::fs::write(path.join("package.json"), r#"{"name":"demo","version":"1.0"}"#).unwrap();
    std::fs::write(path.join("roles/auditor.json"), r#"{"name":"auditor","allowedEffects":["read"]}"#).unwrap();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"})),
        said("Checked."),
        said("Audit complete."),
    ]);
    let cmd = installed_profile(&home, server.port);
    let mut t = Terminal::with_command(cmd);
    t.press("delegate to the auditor child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Audit complete.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    assert_eq!(names(&bodies[1]), ["grep"]);
}

#[test]
fn unavailable_reviewer_returns_role_failure_without_a_child_request() {
    let (_dir, home) = home();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(agent.join("roles")).unwrap();
    std::fs::write(agent.join("roles/auditor.json"), r#"{"name":"auditor","modelRole":"reviewer"}"#).unwrap();
    std::fs::write(agent.join("models.json"), json!({"providers":{"openai":{
        "modelOverrides":{"gpt-5.4":{"input":["image"]},"gpt-4.1-mini":{"input":["image"]}}
    }}}).to_string()).unwrap();
    std::fs::write(agent.join("settings.json"), json!({"modelRoles":{
        "worker":"openai/gpt-4.1-mini","reviewer":"missing/model"
    }}).to_string()).unwrap();
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"})),
        said("Unavailable."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", SIX, "--no-session"]);
    t.press("delegate to the auditor child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Unavailable.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(result(&bodies[1]), json!(
        "Subagent subagent-1\nrole: auditor\nbackend: internal\nstatus: failed\nsummary: No text-capable model is available for the reviewer role.\nerror: model role unavailable: reviewer"
    ));
}

/// test_subagent_artifact_results.py:63–97. The approved child can return
/// declarations, but only the owning session receives retained references.
#[test]
fn declared_auditor_files_are_promoted_once_and_unavailable_paths_are_masked() {
    let (dir, root) = home();
    let home = root.join("workspace");
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(agent.join("roles")).unwrap();
    std::fs::write(
        agent.join("roles/auditor.json"),
        json!({
            "name":"auditor", "allowedEffects":["read"], "artifactPolicy":"declared", "resultSchema":{}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(home.join("good.txt"), "evidence").unwrap();
    std::fs::write(home.join("bad.bin"), [0xff, 0xfe]).unwrap();
    std::fs::create_dir(home.join("artifact-dir")).unwrap();
    std::fs::write(dir.path().join("outside.txt"), "outside").unwrap();
    std::os::unix::fs::symlink(root.join("outside.txt"), home.join("escape.txt")).unwrap();
    let paths = ["good.txt", "bad.bin", "artifact-dir", "escape.txt", "missing.txt"];
    let summary = paths
        .iter()
        .map(|p| home.join(p).display().to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let expand = |n, section| {
        call_as(
            n,
            "expand_subagent_result",
            json!({"taskId":"subagent-1","section":section}),
        )
    };
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"})),
        said(&json!({"summary":summary,"output":{},"artifacts":paths}).to_string()),
        expand(2, "files"),
        expand(3, "errors"),
        expand(4, "final_response"),
        expand(5, "all"),
        said("Audit complete."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", SIX]);
    t.press("delegate to the auditor child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Audit complete.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 7);
    let files = result(&bodies[3]);
    let id = files.as_str().unwrap().split_once("artifacts:\n- ").unwrap().1;
    assert!(id.starts_with("artifact-") && id.len() == 41, "{id}");
    let visible = result(&bodies[2]);
    assert!(
        visible
            .as_str()
            .unwrap()
            .ends_with(&format!("summary: {id}{}", " [artifact unavailable]".repeat(4)))
    );
    assert!(result(&bodies[4]).as_str().unwrap().ends_with(
        "artifact_unavailable:invalid_utf8\nartifact_unavailable:invalid_source\nartifact_unavailable:outside_workspace\nartifact_unavailable:invalid_source"));
    for body in &bodies[5..] {
        let expanded = result(body);
        let text = expanded.as_str().unwrap();
        assert!(text.contains(id) && !text.contains(home.to_str().unwrap()));
        assert!(paths.iter().all(|path| !text.contains(path)));
    }
    assert!(
        result(&bodies[6])
            .as_str()
            .unwrap()
            .contains(&format!("files:\nartifacts:\n- {id}"))
    );
    let catalog = agent.join("sessions");
    let mut paths = vec![];
    sidecars(&catalog, &mut paths);
    assert_eq!(paths.len(), 1);
    let rows = std::fs::read_to_string(&paths[0]).unwrap();
    let row: Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(row["id"], id);
    assert_eq!(row["kind"], "subagent-output");
    assert_eq!(row["retained"], true);
    let owner = paths[0]
        .strip_prefix(&catalog)
        .unwrap()
        .to_str()
        .unwrap()
        .strip_suffix(".artifacts.jsonl")
        .unwrap();
    let store = waing_host::artifacts::Store::new(&agent, &catalog, Default::default()).unwrap();
    assert_eq!(store.read(owner, id, 0, 51200).unwrap(), b"evidence");
    assert!(store.read("different.jsonl", id, 0, 51200).is_err());
}

fn sidecars(root: &Path, out: &mut Vec<PathBuf>) {
    for item in std::fs::read_dir(root).unwrap() {
        let p = item.unwrap().path();
        if p.is_dir() {
            sidecars(&p, out);
        } else if p.to_string_lossy().ends_with(".artifacts.jsonl") {
            out.push(p);
        }
    }
}

#[test]
fn declared_and_trace_retains_only_the_public_submission_receipt() {
    let (_dir, home) = home();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(agent.join("roles")).unwrap();
    std::fs::write(
        agent.join("roles/auditor.json"),
        json!({
            "name":"auditor","allowedTools":[],"artifactPolicy":"declared_and_trace",
            "resultSchema":{"type":"string"},"resultTransport":"tool_call"
        })
        .to_string(),
    )
    .unwrap();
    let name = "submit_typed_result_8e8560771fbf15d2";
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"})),
        call_as(
            2,
            name,
            json!({"summary":"Checked","output":"private-synthetic-output","artifacts":[]}),
        ),
        call_as(
            3,
            "expand_subagent_result",
            json!({"taskId":"subagent-1","section":"files"}),
        ),
        call_as(
            4,
            "expand_subagent_result",
            json!({"taskId":"subagent-1","section":"tool_trace"}),
        ),
        said("Audit complete."),
    ]);
    let mut t = Terminal::start(&home, server.port, &["--tools", SIX]);
    t.press("delegate to the auditor child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Audit complete.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    let preview = result(&bodies[4]);
    assert!(preview.as_str().unwrap().contains("[typed result omitted]"));
    assert!(!preview.as_str().unwrap().contains("private-synthetic-output"));
    let files = result(&bodies[3]);
    let id = files.as_str().unwrap().split_once("artifacts:\n- ").unwrap().1;
    let catalog = agent.join("sessions");
    let mut paths = vec![];
    sidecars(&catalog, &mut paths);
    assert_eq!(paths.len(), 1);
    let row: Value = serde_json::from_str(&std::fs::read_to_string(&paths[0]).unwrap()).unwrap();
    assert_eq!(row["kind"], "subagent-trace");
    assert_eq!(row["retained"], true);
    let owner = paths[0]
        .strip_prefix(&catalog)
        .unwrap()
        .to_str()
        .unwrap()
        .strip_suffix(".artifacts.jsonl")
        .unwrap();
    let store = waing_host::artifacts::Store::new(&agent, &catalog, Default::default()).unwrap();
    let trace: Value = serde_json::from_slice(&store.read(owner, id, 0, 51200).unwrap()).unwrap();
    assert_eq!(trace.as_array().unwrap().len(), 1);
    assert_eq!(trace[0].as_object().unwrap().len(), 6);
    assert!(trace[0]["toolCallId"].as_str().unwrap().starts_with("call_2"));
    assert_eq!(trace[0]["toolName"], name);
    assert_eq!(trace[0]["status"], "ok");
    assert_eq!(trace[0]["argsPreview"], "[typed result omitted]");
    assert_eq!(trace[0]["resultPreview"], "Typed result accepted.");
    assert!(trace[0]["elapsedMs"].is_u64());
}

#[test]
fn unsaved_auditor_returns_a_session_local_reference_without_a_sidecar() {
    let (_dir, home) = home();
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(agent.join("roles")).unwrap();
    std::fs::write(
        agent.join("roles/auditor.json"),
        json!({
            "name":"auditor","artifactPolicy":"declared","resultSchema":{}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(home.join("note.txt"), "evidence").unwrap();
    let server = scripted(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"})),
        said(&json!({"summary":"note.txt","output":{},"artifacts":["note.txt"]}).to_string()),
        call_as(
            2,
            "expand_subagent_result",
            json!({"taskId":"subagent-1","section":"files"}),
        ),
        vec![],
        said("Audit complete."),
    ], |index, request, frames| {
        if index == 3 {
            let files = result(request);
            let id = files.as_str().unwrap().split_once("artifacts:\n- ").unwrap().1;
            *frames = call_as(3, "read", json!({"path":id,"byte_offset":1,"byte_limit":3}));
        }
    });
    let mut t = Terminal::start(&home, server.port, &["--tools", &format!("read,{SIX}"), "--no-session"]);
    t.press("delegate to the auditor child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Audit complete.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    let summary = result(&bodies[2]);
    let id = summary.as_str().unwrap().split_once("summary: ").unwrap().1;
    assert!(id.starts_with("artifact-") && id.len() == 41, "{id}");
    assert!(
        result(&bodies[3])
            .as_str()
            .unwrap()
            .ends_with(&format!("artifacts:\n- {id}"))
    );
    assert!(result(&bodies[4]).as_str().unwrap().starts_with("vid\n"), "{}", result(&bodies[4]));
    let mut paths = vec![];
    sidecars(&agent, &mut paths);
    assert!(paths.is_empty());
    assert!(!agent.join("artifacts").exists());
}

/// Path.expanduser precedes workspace confinement (subagent_runtime_support.py:54–61).
fn home_declaration(inside: bool) {
    let (_temp, home) = home();
    let cwd = if inside { home.clone() } else { home.join("workspace") };
    let agent = home.join(".waing/agent");
    std::fs::create_dir_all(agent.join("roles")).unwrap();
    std::fs::create_dir_all(cwd.join("~")).unwrap();
    std::fs::write(
        agent.join("roles/auditor.json"),
        r#"{"name":"auditor","artifactPolicy":"declared","resultSchema":{}}"#,
    )
    .unwrap();
    let absolute = home.join("note.txt");
    std::fs::write(&absolute, "expanded source").unwrap();
    std::fs::write(cwd.join("~/note.txt"), "literal decoy").unwrap();
    let answer = json!({
        "summary":format!("~/note.txt {}", absolute.display()),
        "output":{}, "artifacts":["~/note.txt"]
    });
    let server = serve(vec![
        call_as(1, "spawn_subagent", json!({"role":"auditor","goal":"Audit"})),
        said(&answer.to_string()),
        call_as(
            2,
            "expand_subagent_result",
            json!({"taskId":"subagent-1","section":"all"}),
        ),
        said("Audit complete."),
    ]);
    let mut t = Terminal::with_command(command(&home, &cwd, server.port, &["--tools", SIX]));
    t.press("delegate to the auditor child agent\r");
    t.panel("Tool approval: spawn_subagent");
    t.press("1\r");
    t.shows("Audit complete.");
    t.press("/exit\r");
    assert_eq!(t.finish(), Some(0));
    let bodies = server.bodies();
    let catalog = agent.join("sessions");
    let mut manifests = vec![];
    sidecars(&catalog, &mut manifests);
    let expanded = result(&bodies[3]);
    let expanded = expanded.as_str().unwrap();
    let replacement = if inside {
        assert_eq!(manifests.len(), 1);
        let owner = manifests[0]
            .strip_prefix(&catalog)
            .unwrap()
            .to_str()
            .unwrap()
            .strip_suffix(".artifacts.jsonl")
            .unwrap();
        let row: Value = serde_json::from_slice(&std::fs::read(&manifests[0]).unwrap()).unwrap();
        let id = row["id"].as_str().unwrap();
        let store = waing_host::artifacts::Store::new(&agent, &catalog, Default::default()).unwrap();
        assert_eq!(
            String::from_utf8(store.read(owner, id, 0, 51200).unwrap()).unwrap(),
            "expanded source"
        );
        id.to_owned()
    } else {
        assert!(manifests.is_empty(), "outside declaration created a retained object");
        assert!(expanded.contains("artifact_unavailable:outside_workspace"));
        "[artifact unavailable]".to_owned()
    };
    let expected = format!("{replacement} {replacement}");
    assert!(
        result(&bodies[2])
            .as_str()
            .unwrap()
            .ends_with(&format!("summary: {expected}"))
    );
    assert!(expanded.contains(&expected));
    assert!(!expanded.contains("note.txt"));
}

#[test]
fn declared_home_path_promotes_expanded_bytes_and_replaces_both_spellings() {
    home_declaration(true);
}

#[test]
fn declared_home_path_outside_workspace_never_uses_a_literal_decoy() {
    home_declaration(false);
}
