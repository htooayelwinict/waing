//! A consumer of the minimal Host can delegate an approved, tool-free turn.
use serde_json::json;
use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
use waing_host::{r#loop::ToolResult, tools::Delegation, runtime::LocalModel};

#[test]
fn explicit_grant_opens_one_child_and_returns_its_result() {
    let approvals = Arc::new(AtomicUsize::new(0));
    let count = approvals.clone();
    let session = Delegation::new(Arc::new(LocalModel), move |call| {
        count.fetch_add(1, Ordering::SeqCst);
        call["arguments"]["role"] == "reader"
    });
    let stop = AtomicBool::new(false);
    assert_eq!(session.definitions().len(), 6);
    let spawn = |role: &str| json!({"name":"spawn_subagent","arguments":{"role":role,"goal":"read this","wait":true}});
    assert!(matches!(session.execute(&spawn("denied"), &stop), ToolResult::Error(_)));
    assert!(matches!(session.execute(&spawn("reader"), &stop), ToolResult::Success { .. }));
    let result = session.execute(&json!({"name":"get_subagent_result","arguments":{"taskId":"subagent-1"}}), &stop);
    assert!(matches!(result, ToolResult::Success {text, ..} if text.contains("read this")));
    assert_eq!(approvals.load(Ordering::SeqCst), 2);
    session.begin_turn(false);
    assert!(matches!(session.execute(&spawn("reader"), &stop), ToolResult::Error(_)));
}

#[test]
fn a_child_receives_the_approved_context_pack() {
    let session = Delegation::new(Arc::new(LocalModel), |_| true);
    let stop = AtomicBool::new(false);
    let spawn = json!({"name":"spawn_subagent","arguments":{"role":"reader","goal":"read this",
        "contextPack":"the approved passage","wait":true}});
    assert!(matches!(session.execute(&spawn, &stop), ToolResult::Success { .. }));
    let result = session.execute(&json!({"name":"get_subagent_result","arguments":{"taskId":"subagent-1"}}), &stop);
    assert!(matches!(result, ToolResult::Success {text, ..} if text.contains("the approved passage")));
}

#[test]
fn cancellation_during_approval_prevents_background_admission() {
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = stop.clone();
    let session = Delegation::new(Arc::new(LocalModel), move |_| {
        cancel.store(true, Ordering::Release);
        true
    });
    let spawn = json!({"name":"spawn_subagent","arguments":{"role":"reader","goal":"read this","wait":false}});
    assert!(matches!(session.execute(&spawn, &stop), ToolResult::Error(_)));
}

#[test]
fn cancellation_reaches_the_running_model() {
    use std::time::{Duration, Instant};
    use waing_host::{Message, r#loop::Response, runtime::Model};
    struct Waiting(std::sync::mpsc::Sender<bool>);
    impl Model for Waiting {
        fn respond(&self, history:&[Message], abort:&AtomicBool, emit:&mut dyn FnMut(&str)) -> Response {
            self.0.send(false).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !abort.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.0.send(abort.load(Ordering::Acquire)).unwrap();
            LocalModel.respond(history, abort, emit)
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let session = Delegation::new(Arc::new(Waiting(tx)), |_| true);
    let stop = AtomicBool::new(false);
    let spawn = json!({"name":"spawn_subagent","arguments":{"role":"reader","goal":"read this","wait":false}});
    assert!(matches!(session.execute(&spawn, &stop), ToolResult::Success { .. }));
    assert!(!rx.recv_timeout(Duration::from_secs(3)).unwrap());
    session.execute(&json!({"name":"cancel_subagent","arguments":{"taskId":"subagent-1"}}), &stop);
    assert!(rx.recv_timeout(Duration::from_secs(4)).unwrap());
}
