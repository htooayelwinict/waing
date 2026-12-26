#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Keep both pipes open through SIGTERM. A client need not close stdin or
//! drain stdout before the program saves the session and retires its journal.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

fn journals(dir: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            if entry.file_name().to_string_lossy().contains(".native-") {
                found.push(entry.path());
            } else {
                found.extend(journals(&entry.path()));
            }
        }
    }
    found
}

fn shutdown(blocked: bool) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("WAING_CODING_AGENT_DIR", home.join(".waing/agent"))
        .current_dir(home)
        .args(["--mode", "rpc", "--offline", "--tools", "echo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    let id = "x".repeat(if blocked { 512 * 1024 } else { 1 });
    writeln!(
        input,
        "{}",
        serde_json::json!({"id":id,"method":"get_state"})
    )
    .unwrap();
    input.write_all(b"{").unwrap();
    // The reply proves the watcher has been installed. In the blocked
    // case the rest of this frame exceeds the pipe's capacity.
    output.read_exact(&mut [0; 1]).unwrap();
    let before = journals(home);
    // SAFETY: this is the live child we started above.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("RPC did not return with both pipes open");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(143));
    assert!(!before.is_empty(), "fixture must own a journal");
    assert_eq!(journals(home), Vec::<PathBuf>::new());
}

struct BusyProvider {
    port: u16,
    received: mpsc::Receiver<()>,
    worker: JoinHandle<()>,
}

impl BusyProvider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready, received) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut head = vec![];
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let length = head.lines().find_map(|line|
                line.strip_prefix("content-length: ")?.parse::<usize>().ok()).unwrap();
            socket.read_exact(&mut vec![0; length]).unwrap();
            ready.send(()).unwrap();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            let _ = socket.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = socket.read(&mut byte);
        });
        Self { port, received, worker }
    }

    fn wait_for_request(&self) {
        self.received.recv_timeout(Duration::from_secs(10)).expect("busy prompt never reached loopback");
    }
}

struct BusyRpc {
    _root: tempfile::TempDir,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    provider: BusyProvider,
}

impl BusyRpc {
    fn start() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let provider = BusyProvider::start();
        let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env("OPENAI_API_KEY", "synthetic-key-for-tests-0123456789")
            .env("WAING_TEST_LOOPBACK_PORT", provider.port.to_string())
            .current_dir(home)
            .args(["--mode", "rpc", "--provider", "openai", "--model", "gpt-5.4", "--approve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            _root: root,
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            provider,
        }
    }

    fn send(&mut self, request: Value) {
        writeln!(self.input, "{request}").unwrap();
        self.input.flush().unwrap();
    }

    fn wait_for_provider(&self) {
        self.provider.wait_for_request();
    }

    fn until_result(&mut self, id: &str) -> Vec<Value> {
        let mut frames = vec![];
        loop {
            let mut line = String::new();
            assert_ne!(self.output.read_line(&mut line).unwrap(), 0, "RPC closed before {id}: {frames:?}");
            let frame: Value = serde_json::from_str(line.trim_end()).unwrap();
            let done = frame["id"] == id && (frame.get("result").is_some() || frame.get("error").is_some());
            frames.push(frame);
            if done { return frames; }
        }
    }

    fn finish(mut self) {
        drop(self.input);
        assert!(self.child.wait().unwrap().success());
        self.provider.worker.join().unwrap();
    }
}

#[test]
fn signal_retires_journal_with_partial_request_and_stdin_open() {
    shutdown(false);
}


#[test]
fn busy_turn_refuses_mutations_but_keeps_abort_and_state_correlated() {
    let mut rpc = BusyRpc::start();
    rpc.send(json!({"id":"turn:one","method":"prompt","params":{"text":"hold"}}));
    rpc.wait_for_provider();
    for request in [
        json!({"id":"model:one","method":"set_model","params":{"provider":"openai","id":"gpt-5.4"}}),
        json!({"id":"thinking:one","method":"set_thinking","params":{"level":"high"}}),
        json!({"id":"compact:one","method":"compact","params":{"focus":"while busy"}}),
        json!({"id":"close:one","method":"close"}),
        json!({"id":"state:one","method":"get_state"}),
        json!({"id":"abort:one","method":"abort"}),
    ] {
        rpc.send(request);
    }

    let frames = rpc.until_result("turn:one");
    for id in ["model:one", "thinking:one", "compact:one", "close:one"] {
        let frame = frames.iter().find(|frame| frame["id"] == id).unwrap();
        assert_eq!(frame["error"]["code"], "busy_session", "{frame}");
    }
    assert_eq!(frames.iter().find(|frame| frame["id"] == "state:one").unwrap()["result"]["busy"], true);
    assert_eq!(frames.iter().find(|frame| frame["id"] == "abort:one").unwrap()["result"]["aborted"], true);
    assert!(frames.iter().any(|frame| frame["id"] == "turn:one"));

    rpc.send(json!({"id":"close:after","method":"close"}));
    assert_eq!(rpc.until_result("close:after").pop().unwrap(), json!({"id":"close:after","result":{"closed":true}}));
    rpc.finish();
}
