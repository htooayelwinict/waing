//! Paired with tools/bash.py::_add_managed_bash_truncation and
//! tools/process.py::_terminal_process_result. No model or external server.
use super::*;
use crate::compose::{Child, Secrets};
use std::{fs, path::PathBuf, sync::Arc};
use waing_host::artifacts::{Limits, Store};

struct Saved {
    _root: tempfile::TempDir,
    agent: PathBuf,
    file: PathBuf,
    given: Secrets,
    protected: Secrets,
    child: Child,
    jobs: Jobs,
}

impl Saved {
    fn open() -> Self {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join("agent");
        let file = agent.join("sessions/test.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"").unwrap();
        let jobs = Jobs {
            agent: Some(agent.clone()),
            service: Service::new(root.path(), Path::new("/bin/bash")).unwrap(),
            prefix: None,
        };
        Self {
            _root: root,
            agent,
            file,
            jobs,
            given: Secrets::default(),
            protected: Secrets::default(),
            child: Arc::new(|_, _, _, _, _, _| Err(String::new())),
        }
    }

    fn tool(&self, name: &str, id: &str, args: Value) -> String {
        let chat = Chat {
            id: "chat",
            file: Some(&self.file),
            cwd: self._root.path(),
            secret: None,
            child: &self.child,
            bound: &Default::default(),
            held: [&self.given, &self.protected],
        };
        let call = json!({"name": name, "id": id, "arguments": args});
        let abort = AtomicBool::new(false);
        let result = if name == "bash" {
            self.jobs.answer(&chat, &call, &abort).unwrap()
        } else {
            self.jobs.execute(&chat, &call, &abort)
        };
        match result {
            ToolResult::Detailed {
                text,
                details,
                terminate: false,
            } => {
                assert!(details["sessionId"].as_str().unwrap().starts_with("proc_"));
                if name == "process" {
                    assert_eq!(details["sessionId"], call["arguments"]["session_id"]);
                }
                assert!(details["nextCursor"].is_u64());
                assert!(details["outputSize"].is_u64());
                assert!(details["durableOutput"].is_boolean());
                assert!(details.get("output").is_none());
                assert!(details.get("command").is_none());
                text
            }
            ToolResult::Error(e) => panic!("{e}"),
            _ => panic!("expected output with process metadata"),
        }
    }

    fn manifest(&self) -> PathBuf {
        self.agent.join("sessions/test.jsonl.artifacts.jsonl")
    }

    fn artifact(&self, text: &str, kind: &str, call: &str, expected: &[u8]) -> String {
        let id = text
            .split_once("Full output artifact: ")
            .expect("missing artifact notice")
            .1
            .split('.')
            .next()
            .unwrap();
        assert!(id.starts_with("artifact-"));
        assert!(text.ends_with(&format!(
            "Full output artifact: {id}. Use read with path={id}, byte_offset=0, byte_limit=51200.]"
        )));
        let store =
            Store::new(&self.agent, &self.agent.join("sessions"), Limits::default()).unwrap();
        let mut bytes = vec![];
        while bytes.len() < expected.len() {
            let page = store
                .read("test.jsonl", id, bytes.len() as u64, 51200)
                .unwrap();
            assert!(!page.is_empty());
            bytes.extend(page);
        }
        assert_eq!(bytes.len(), expected.len());
        assert!(bytes == expected);
        assert!(store.read("other.jsonl", id, 0, 51200).is_err());
        let manifest = fs::read_to_string(self.manifest()).unwrap();
        let entry: Value = serde_json::from_str(manifest.lines().last().unwrap()).unwrap();
        assert_eq!(entry["kind"], kind);
        assert_eq!(entry["id"], id);
        assert_eq!(entry["producer"]["toolCallId"], call);
        id.into()
    }
}

#[test]
fn reference_clipped_bash_promotes_the_full_output_only_when_truncated() {
    let s = Saved::open();
    assert_eq!(
        s.tool("bash", "short", json!({"command":"printf short"})),
        "short"
    );
    assert!(!s.manifest().exists());
    let text = s.tool(
        "bash",
        "long",
        json!({"command":"printf '%070000d\\nend\\n' 0","yield_time_ms":10000}),
    );
    assert!(
        text.starts_with("end\n\n[Showing lines 2-2 of 2. "),
        "{text}"
    );
    s.artifact(
        &text,
        "bash-output",
        "long",
        format!("{}\nend\n", "0".repeat(70000)).as_bytes(),
    );
}

#[test]
fn reference_terminal_wait_and_recovery_promote_but_regular_poll_does_not() {
    let s = Saved::open();
    let launch = s.tool(
        "bash",
        "start",
        json!({"command":"read line; printf sample","stdin":"open","yield_time_ms":0}),
    );
    let pid = launch.split_whitespace().nth(1).unwrap();
    s.tool(
        "process",
        "write",
        json!({"action":"write","session_id":pid,"input":"go"}),
    );
    assert!(!s.manifest().exists());
    let control = |call, action, cursor| {
        s.tool(
            "process",
            call,
            json!({"action":action, "session_id":pid,"cursor":cursor}),
        )
    };
    let waited = control("wait", "wait", 0);
    let a = s.artifact(&waited, "process-output", "wait", b"sample");
    let poll = control("poll", "poll", 0);
    assert!(!poll.contains("artifact-"));
    let recovered = control("recovered", "poll", 999);
    assert!(recovered.starts_with("Recovered from invalid cursor 999"));
    let b = s.artifact(&recovered, "process-output", "recovered", b"sample");
    assert_ne!(a, b);
    assert_eq!(fs::read_to_string(s.manifest()).unwrap().lines().count(), 2);
}

#[test]
fn promotion_masks_both_initial_and_later_keys_before_storage() {
    let s = Saved::open();
    s.given.write().unwrap().push("synthetic-first".into());
    let launch=s.tool("bash","start",json!({"command":"read line; printf 'synthetic-first and synthetic-next'","stdin":"open","yield_time_ms":0}));
    let pid = launch.split_whitespace().nth(1).unwrap();
    s.protected.write().unwrap().push("synthetic-next".into());
    s.tool(
        "process",
        "write",
        json!({"action":"write","session_id":pid,"input":"go"}),
    );
    let waited = s.tool(
        "process",
        "wait",
        json!({"action":"wait","session_id":pid,"cursor":0}),
    );
    s.artifact(
        &waited,
        "process-output",
        "wait",
        b"[redacted] and [redacted]",
    );
}

#[test]
fn outside_session_cannot_promote_into_the_profile_store() {
    let mut s = Saved::open();
    s.file = s._root.path().join("external.jsonl");
    fs::write(&s.file, b"").unwrap();
    let output = s.tool(
        "bash",
        "long",
        json!({"command":"printf '%070000d\\nend\\n' 0","yield_time_ms":10000}),
    );
    assert!(!output.contains("artifact-"));
    assert!(!s.manifest().exists());
    assert!(!s.agent.join("artifacts").exists());
    assert!(
        !s._root
            .path()
            .join("external.jsonl.artifacts.jsonl")
            .exists()
    );
}

#[test]
fn producer_id_with_a_known_key_is_omitted_before_writing_the_manifest() {
    let s = Saved::open();
    let key = "synthetic-producer-key";
    s.protected.write().unwrap().push(key.into());
    let output = s.tool(
        "bash",
        &format!("prefix-{key}-suffix"),
        json!({"command":"printf '%070000d\\nsynthetic-producer-key\\n' 0","yield_time_ms":10000}),
    );
    let manifest = fs::read_to_string(s.manifest()).unwrap();
    let entry: Value = serde_json::from_str(manifest.lines().next().unwrap()).unwrap();
    let id = entry["id"].as_str().unwrap();
    assert!(output.contains(id));
    let store = Store::new(&s.agent, &s.agent.join("sessions"), Limits::default()).unwrap();
    let tail = store.read("test.jsonl", id, 70001, 51200).unwrap();
    assert_eq!(tail, b"[redacted]\n");
    assert!(!manifest.contains(key), "the manifest leaked a known key");
    assert!(entry["producer"]["toolCallId"].is_null());
}

#[test]
fn durable_detached_poll_wait_and_export_after_reopening() {
    let mut s = Saved::open();
    let launch = s.tool(
        "bash",
        "start",
        json!({"command":"read line; printf '雪done\\n'","stdin":"open","yield_time_ms":0}),
    );
    let id = launch.split_whitespace().nth(1).unwrap();
    s.tool(
        "process",
        "send",
        json!({"action":"write","session_id":id,"input":"go"}),
    );
    let settled = s
        .jobs
        .service
        .control(
            "chat",
            &json!({"action":"wait","session_id":id,"cursor":0}),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(settled.state, State::Exited(0));
    let poll = json!({"action":"poll","session_id":id,"cursor":3});
    let before = s.tool("process", "poll", poll.clone());
    assert!(
        before.starts_with("done\n") && before.contains("exited with code 0"),
        "{before}"
    );
    assert!(!s.manifest().exists());
    s.jobs.service = Service::new(s._root.path(), Path::new("/bin/bash")).unwrap();
    assert_eq!(s.tool("process", "reopen", poll), before);
    assert!(!s.manifest().exists());
    let waited = s.tool(
        "process",
        "wait",
        json!({"action":"wait","session_id":id,"cursor":0}),
    );
    assert!(waited.starts_with("雪done\n"));
    s.artifact(&waited, "process-output", "wait", "雪done\n".as_bytes());
    let tail = s.tool(
        "process",
        "tail",
        json!({"action":"poll","session_id":id,"cursor":1}),
    );
    assert!(tail.starts_with("Recovered from invalid cursor 1"));
    s.artifact(&tail, "process-output", "tail", "雪done\n".as_bytes());
}

#[test]
fn durable_detached_storage_masks_keys_held_when_the_driver_settles() {
    let mut s = Saved::open();
    s.given.write().unwrap().push("synthetic-first".into());
    let launch=s.tool("bash","start",json!({"command":"read line; printf 'synthetic-first and synthetic-next'","stdin":"open","yield_time_ms":0}));
    let id = launch.split_whitespace().nth(1).unwrap();
    s.protected.write().unwrap().push("synthetic-next".into());
    s.tool(
        "process",
        "send",
        json!({"action":"write","session_id":id,"input":"go"}),
    );
    let reply = s
        .jobs
        .service
        .control(
            "chat",
            &json!({"action":"wait","session_id":id,"cursor":0}),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(reply.state, State::Exited(0));
    s.jobs.service = Service::new(s._root.path(), Path::new("/bin/bash")).unwrap();
    s.jobs.service.enable_completions(&s.agent);
    let output = s.jobs.service.completed_output("reopened", id).unwrap();
    assert_eq!(output, "*************** and **************");
    assert_eq!(output.len(), reply.next);
}
