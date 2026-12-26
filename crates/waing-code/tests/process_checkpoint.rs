#![cfg(unix)]

use serde_json::{Value, json};
use std::{path::Path, sync::atomic::AtomicBool};
use waing_code::{core::contracts::Message, processes::managed::Service};

fn message(v: Value) -> Message {
    serde_json::from_value(v).unwrap()
}
fn tool(id: &str, status: &str, next: usize) -> Message {
    message(json!({"role":"toolResult","content":[],"details":{
        "sessionId":id,"status":status,"nextCursor":next,"outputSize":next,
        "durableOutput":true,"command":"not checkpoint data"
    }}))
}

#[test]
fn process_checkpoint_uses_only_structured_owned_observations() {
    let root = tempfile::tempdir().unwrap();
    let new_service = || Service::new(root.path(), Path::new("/bin/bash")).unwrap();
    let service = new_service();
    service.enable_completions(root.path());
    let id = "proc_1234567890abcdef1234567890abcdef";
    let other = "proc_00000000000000000000000000000000";
    let history = [
        message(json!({"role":"user","content":other})),
        tool("proc_INVALID", "running", 999),
        tool(id, "running", 2),
        message(
            json!({"role":"assistant","content":[{"type":"toolCall","name":"process","arguments":{"session_id":id}}]}),
        ),
    ];
    service
        .launch(
            "owner",
            id,
            &json!({"command":"printf hello; exit 7"}),
            &AtomicBool::new(false),
        )
        .unwrap();
    let records = service.checkpoint_records("owner", &history);
    assert_eq!(
        json!(records),
        json!([{"sessionId":id,"status":"exited","outputSize":5,"cursor":5,"exitCode":7,"durableOutput":true}])
    );
    assert_eq!(
        service.checkpoint_records("different", &history)[0]["status"],
        "unavailable"
    );
    let restarted = new_service();
    let missing = restarted.checkpoint_records("owner", &history);
    assert_eq!(
        json!(missing),
        json!([{"sessionId":id,"status":"unavailable","outputSize":2,"cursor":2,"exitCode":null,"durableOutput":false}])
    );
    let prior = message(
        json!({"role":"compactionSummary","summary":"note","details":{"managedProcesses":records}}),
    );
    assert_eq!(restarted.checkpoint_records("owner", &[prior]), records);
    drop(service);
    restarted.enable_completions(root.path());
    assert_eq!(restarted.checkpoint_records("owner", &history), records);
    let other_workspace = tempfile::tempdir().unwrap();
    let other = Service::new(other_workspace.path(), Path::new("/bin/bash")).unwrap();
    other.enable_completions(root.path());
    assert_eq!(other.checkpoint_records("owner", &history), missing);
}

#[test]
fn process_checkpoint_prioritizes_active_references_and_limits_records() {
    let root = tempfile::tempdir().unwrap();
    let service = Service::new(root.path(), Path::new("/bin/bash")).unwrap();
    let id = "proc_ffffffffffffffffffffffffffffffff";
    let mut history = vec![tool(id, "running", 0)];
    history.extend((0..10000).map(|n| tool(&format!("proc_{n:032x}"), "running", n)));
    history.push(tool(id, "exited", 44));
    let records = service.checkpoint_records("owner", &history);
    assert_eq!(records.len(), 16);
    assert_eq!(records[0]["cursor"], 9999);
    assert_eq!(records[15]["cursor"], 9984);
    assert!(records.iter().all(|r| r["status"] == "unavailable"));
}
