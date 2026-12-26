//! WP-R1 slice B1. The settled record of a turn is the turn, exactly: what
//! was said is not masked on its way into the journal, and the journal keeps
//! one copy of it.
use serde_json::Value;
use std::path::Path;
use waing_host::contracts::*;
use waing_host::runtime;

/// Text that only looks sensitive: code, not a credential.
const SPOKEN: &str = "def login(password: str):\n    token = abc\n\n```python\nclass Model:\n    def __init__(self, max_tokens):\n        self.max_tokens = max_tokens\n```\n";

fn open(dir: &Path) -> Owner {
    Owner::open_persistent(
        dir,
        Config {
            version: (1, 0),
            principal: "local".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap()
}
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new("chat").unwrap(),
        generation: 1,
    }
}
fn turn(id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}
fn record(handle: &Handle, id: &str) -> Value {
    let OperationState::Terminal { result, .. } =
        handle.lookup(OperationId::new(id).unwrap()).unwrap()
    else {
        panic!("not settled")
    };
    serde_json::from_str(&result).unwrap()
}
/// Every file below `dir`, as bytes.
fn bytes_below(dir: &Path) -> Vec<u8> {
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(bytes_below(&path));
        } else {
            out.extend(std::fs::read(&path).unwrap());
        }
    }
    out
}

#[test]
fn the_settled_record_holds_what_was_said_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let handle = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let fixture = runtime::Offline::default();
    runtime::execute(&handle, 1, turn("op", SPOKEN), None, &fixture).unwrap();
    let record = record(&handle, "op");
    assert_eq!(record["transcript"][0]["content"], SPOKEN);
    assert!(!record.to_string().contains("[REDACTED]"), "{record}");
    // The same after the journal is opened again.
    drop(handle);
    let handle = open(dir.path())
        .session(SessionSpec::Resume(key()))
        .unwrap();
    assert_eq!(
        self::record(&handle, "op")["transcript"][0]["content"],
        SPOKEN
    );
}

#[test]
fn the_journal_keeps_no_second_copy_of_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let handle = open(dir.path())
        .session(SessionSpec::Create(key()))
        .unwrap();
    let fixture = runtime::Offline::default();
    runtime::execute(&handle, 1, turn("op", SPOKEN), None, &fixture).unwrap();
    drop(handle);
    let stored = bytes_below(dir.path());
    let stored = String::from_utf8_lossy(&stored);
    assert!(!stored.contains("\"transcripts\""), "a private second copy");
}
