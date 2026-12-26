#![cfg(unix)]
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use waing_host::{
    automation::{self, NativeSession, SessionState},
    contracts::*,
    r#loop::{Callbacks, Response, ToolResult},
    runtime,
};
struct Wait(AtomicBool);
impl Callbacks for Wait {
    fn respond(&self, history: &[Message]) -> Response {
        runtime::Offline::default().respond(history)
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, cancel: &AtomicBool) -> ToolResult {
        self.0.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(3);
        while !cancel.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(cancel.load(Ordering::SeqCst), "tool did not receive abort");
        ToolResult::Error("aborted".into())
    }
}
#[test]
fn live_rpc_aborts_only_running_operation() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "user".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("rpc").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let callbacks = Wait(AtomicBool::new(false));
    let state = SessionState {
        session_id: "rpc".into(),
        provider: "local".into(),
        model: "fixture".into(),
        cwd: "/fixture".into(),
        thinking: "off".into(),
        count: 0,
    };
    let app = NativeSession::notifying(state, &handle, |request, started| {
        let mut session = waing_host::r#loop::SessionState::new(&callbacks);
        runtime::execute_notifying(&handle, epoch, request, None, &mut session, started)
    });
    let (mut client, server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    std::thread::scope(|s| {
        let app = &app;
        let worker = s.spawn(move || {
            automation::run_rpc(app, BufReader::new(server.try_clone().unwrap()), server).unwrap()
        });
        let mut lines = BufReader::new(client.try_clone().unwrap())
            .lines()
            .map(|l| serde_json::from_str::<Value>(&l.unwrap()).unwrap());
        client
            .write_all(b"{\"id\":1,\"method\":\"prompt\",\"params\":{\"text\":\"wait\"}}\n")
            .unwrap();
        let first = lines.next().unwrap();
        assert_eq!(first["id"], 1);
        assert_eq!(first["event"]["type"], "agent_start");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !callbacks.0.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        client
            .write_all(b"{\"id\":2,\"method\":\"continue\"}\n{\"id\":3,\"method\":\"abort\"}\n")
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let replies: Vec<_> = lines.collect();
        assert!(
            replies
                .iter()
                .any(|v| v["id"] == 2 && v["error"]["code"] == "busy_session")
        );
        assert!(
            replies
                .iter()
                .any(|v| v["id"] == 3 && v["result"]["aborted"] == true)
        );
        assert!(
            replies
                .iter()
                .any(|v| v["id"] == 1 && v["result"]["stopReason"] == "aborted")
        );
        assert!(!replies.iter().any(|v| v["event"]["type"] == "agent_start"));
        assert_eq!(worker.join().unwrap(), 0);
    });
}
