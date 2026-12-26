use super::*;
use crate::mcp::proxy::Pipe;
use std::{
    io,
    os::unix::fs::{PermissionsExt, symlink},
    sync::Mutex,
    time::Duration,
};

#[derive(Default)]
struct Trace {
    opened: usize,
    finished: usize,
    methods: Vec<String>,
}

struct Fixture(Arc<Mutex<Trace>>);

impl LocalHost for Fixture {
    fn open(&self, server: &Server, env: &[(String, String)]) -> io::Result<Box<dyn Pipe>> {
        assert!(env.is_empty());
        assert_eq!(server.name, "owned");
        assert_eq!(server.timeout_ms, Some(60_000));
        self.0.lock().unwrap().opened += 1;
        Ok(Box::new(Channel(self.0.clone(), vec![])))
    }

    fn image_contains(&self, _: &Value, _: &[String]) -> bool {
        panic!("facade cannot send images")
    }
}

struct Channel(Arc<Mutex<Trace>>, Vec<u8>);

impl Pipe for Channel {
    fn send(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let msg: Value = serde_json::from_slice(bytes).unwrap();
        let method = msg["method"].as_str().unwrap();
        self.0.lock().unwrap().methods.push(method.into());
        let result = match method {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
            "notifications/initialized" => return Ok(bytes.len()),
            "tools/call" if msg["params"]["name"] == "recent" => json!({
                "content":[{"type":"text","text":"done","_meta":{"private":"hidden"}}],
                "structuredContent":{"count":1}, "isError":false, "_meta":{"secret":"hidden"}
            }),
            "tools/call" if msg["params"]["name"] == "lost" => return Ok(bytes.len()),
            _ => panic!("unexpected facade method"),
        };
        self.1 = json!({"jsonrpc":"2.0","result":result,"id":msg["id"]}).to_string().into_bytes();
        self.1.push(b'\n');
        Ok(bytes.len())
    }

    fn receive(&mut self, bytes: &mut [u8]) -> io::Result<Option<usize>> {
        let size = self.1.len();
        bytes[..size].copy_from_slice(&self.1);
        self.1.clear();
        Ok(Some(size))
    }

    fn finish(&mut self, _: Duration) {
        self.0.lock().unwrap().finished += 1;
    }
}

fn fixture(root: &Path, trace: &Arc<Mutex<Trace>>) -> Facade {
    let command = root.join("fixture");
    std::fs::write(&command, b"never executed").unwrap();
    std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
    Facade::new(root, &command, &[], "owned", &["recent", "lost"], Arc::new(Fixture(trace.clone()))).unwrap()
}

#[test]
fn facade_bypasses_discovery_and_never_replays_an_uncertain_send() {
    let dir = tempfile::tempdir().unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut client = fixture(dir.path(), &trace);
    let running = AtomicBool::new(false);
    for denied in ["mcp", "tools.list", "reconnect", "other"] {
        assert!(client.call(denied, &json!({}), &running).is_err());
    }
    assert!(client.call("recent", &json!({}), &AtomicBool::new(true)).is_err());
    assert_eq!(trace.lock().unwrap().opened, 0);
    let result = client.call("recent", &json!({}), &running).unwrap();
    assert_eq!(result, json!({
        "content":[{"type":"text","text":"done"}], "structuredContent":{"count":1}, "isError":false
    }));
    for _ in 0..2 {
        assert!(client.call("lost", &json!({}), &running).is_err());
    }
    drop(client);
    let state = trace.lock().unwrap();
    assert_eq!((state.opened, state.finished), (1, 1));
    assert_eq!(state.methods, ["initialize", "notifications/initialized", "tools/call", "tools/call"]);
}

#[test]
fn facade_refuses_a_substituted_command_before_lazy_start() {
    let dir = tempfile::tempdir().unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut client = fixture(dir.path(), &trace);
    let command = dir.path().join("fixture");
    std::fs::rename(&command, dir.path().join("old")).unwrap();
    symlink(std::env::current_exe().unwrap(), &command).unwrap();
    assert!(client.call("recent", &json!({}), &AtomicBool::new(false)).is_err());
    assert_eq!(trace.lock().unwrap().opened, 0);
}

#[test]
fn facade_refuses_invalid_content_before_rendering() {
    for invalid in [
        json!({"content":[{"type":"image","data":"hidden"}]}),
        json!({"content":[{"type":"text","text":{}}]}),
        json!({"content":[],"isError":1}),
        json!({"content":[],"structuredContent":[]}),
    ] {
        assert!(public_result(invalid).is_err());
    }
}
