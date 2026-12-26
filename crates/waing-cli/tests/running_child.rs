//! WP10b-29: a second parent turn observes a still-running background reviewer.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::AsRawFd,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(20);
const GOAL: &str = "Identify sample marigold-43";
const ANSWER: &str = "Specimen amber-72";

struct Request {
    socket: TcpStream,
    body: Value,
}

impl Request {
    // Keep the connection open until its caller explicitly sends a reply.
    fn accept(server: &TcpListener) -> Self {
        let mut fd = libc::pollfd {
            fd: server.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one initialized entry and server owns its descriptor.
        let ready = unsafe { libc::poll(&mut fd, 1, LIMIT.as_millis() as i32) };
        assert_eq!(ready, 1, "missing loopback request");
        let (socket, _) = server.accept().unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.set_write_timeout(Some(LIMIT)).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        Self {
            socket,
            body: serde_json::from_slice(&bytes).unwrap(),
        }
    }

    fn output(&self, id: &str) -> Option<&str> {
        let mut results = self.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == id);
        let output = results.next()?["output"].as_str().unwrap();
        assert!(results.next().is_none(), "duplicate result for {id}");
        Some(output)
    }

    fn reply(mut self, item: Value) {
        let mut data = String::new();
        if item["type"] == "message" {
            let delta =
                json!({"type":"response.output_text.delta","delta":item["content"][0]["text"]});
            data.push_str(&format!("data: {delta}\n\n"));
        }
        let done = json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[item]}});
        data.push_str(&format!("data: {done}\n\n"));
        write!(self.socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}", data.len()).unwrap();
    }

    fn say(self, text: &str) {
        self.reply(json!({"type":"message","content":[{"type":"output_text","text":text}]}));
    }

    fn call(self, id: &str, name: &str, args: Value) {
        self.reply(
            json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
                          "name":name,"arguments":args.to_string(),"status":"completed"}),
        );
    }
}

struct Cli(Child);

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Cli {
    fn prompt(&mut self, id: &str, text: &str) {
        let frame = json!({"id":id,"method":"prompt","params":{"text":text}});
        writeln!(self.0.stdin.as_mut().unwrap(), "{frame}").unwrap();
    }
}

fn finished(frames: &Receiver<String>, id: &str, answer: &str, tools: &[&str]) {
    let mut starts = Vec::new();
    loop {
        let line = frames.recv_timeout(LIMIT).expect("missing RPC result");
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["id"], id, "{frame}");
        if frame["event"]["type"] == "tool_execution_start" {
            starts.push(frame["event"]["toolName"].as_str().unwrap().to_owned());
        }
        if let Some(result) = frame.get("result") {
            assert_eq!(result["text"], answer, "{frame}");
            assert_eq!(starts, tools);
            return;
        }
    }
}

#[test]
fn running_reviewer_survives_the_next_parent_turn() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    std::fs::create_dir_all(&agent).unwrap();
    // Explicitly preapprove the spawn's four effects in this disposable home.
    // RPC has no approval panel. Keep enforcement on and disable provider retries.
    let settings = json!({"toolPolicy":{"mode":"enforce","autoAllowEffects":
        ["read","write","execute","network"]},"retry":{"enabled":false}});
    std::fs::write(agent.join("settings.json"), settings.to_string()).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let bin =
        std::env::var_os("WAING_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_waing").into());
    let mut cli = Cli(Command::new(bin)
        .args([
            "--mode",
            "rpc",
            "--no-session",
            "--approve",
            "--provider",
            "openai",
            "--model",
            "gpt-5.4",
            "--tools",
            "read,spawn_subagent,list_subagents,wait_subagent",
        ])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .env("OPENAI_API_KEY", "synthetic-key-for-tests-0123456789")
        .env(
            "WAING_TEST_LOOPBACK_PORT",
            server.local_addr().unwrap().port().to_string(),
        )
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap());
    let stdout = cli.0.stdout.take().unwrap();
    let (send, frames) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });

    cli.prompt(
        "first",
        "Delegate this to a reviewer agent in the background",
    );
    Request::accept(&server).call(
        "call_1",
        "spawn_subagent",
        json!({"role":"reviewer","goal":GOAL,"wait":false}),
    );

    // Either request can arrive first. Only the parent has the spawn result.
    let a = Request::accept(&server);
    let b = Request::accept(&server);
    let (parent, child) = if a.output("call_1").is_some() {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(child.output("call_1"), None);
    assert!(child.body["input"].to_string().contains(GOAL));
    assert_eq!(
        parent.output("call_1"),
        Some(
            "Spawned subagent subagent-1\nrole: reviewer\nstatus: queued\nsummary: waiting for result"
        )
    );
    parent.say("Queued.");
    finished(&frames, "first", "Queued.", &["spawn_subagent"]);

    let second = "List the subagents and wait for the reviewer";
    cli.prompt("second", second);
    let next = Request::accept(&server);
    assert!(next.body["input"].to_string().contains(second));
    next.call("call_2", "list_subagents", json!({}));
    let listed = Request::accept(&server);
    assert_eq!(
        listed.output("call_2").unwrap(),
        format!("Subagents:\n- subagent-1 [internal] reviewer: running - {GOAL}")
    );
    listed.call("call_3", "wait_subagent", json!({"taskId":"subagent-1"}));
    child.say(ANSWER);
    let waited = Request::accept(&server);
    assert_eq!(
        waited.output("call_3").unwrap(),
        format!(
            "Subagent subagent-1\nrole: reviewer\nbackend: internal\nstatus: completed\nsummary: {ANSWER}"
        )
    );
    waited.say("Collected.");
    finished(
        &frames,
        "second",
        "Collected.",
        &["list_subagents", "wait_subagent"],
    );

    drop(cli.0.stdin.take());
    assert_eq!(
        frames.recv_timeout(LIMIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    reader.join().unwrap();
    assert!(cli.0.wait().unwrap().success());
    server.set_nonblocking(true).unwrap();
    assert_eq!(
        server.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "unexpected extra provider request"
    );
}
