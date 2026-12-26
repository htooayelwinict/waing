use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use waing_host::{contracts::*, r#loop::*, runtime};
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new("session").unwrap(),
        generation: 1,
    }
}
fn request() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("op").unwrap(),
        turn: Turn::Prompt {
            text: "hi".into(),
            images: vec![],
        },
    }
}
fn owner(dir: &std::path::Path) -> Owner {
    Owner::open_persistent(
        dir,
        Config {
            version: (1, 0),
            principal: "member".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap()
}
struct Boundary {
    owner: Owner,
    handle: Handle,
    mode: &'static str,
    calls: AtomicUsize,
    seen: AtomicBool,
}
impl Callbacks for Boundary {
    fn respond(&self, h: &[Message]) -> Response {
        let response = runtime::Offline::default().respond(h);
        if self.mode == "late" {
            self.handle.cancel(request().operation).unwrap();
        }
        response
    }
    fn authorize(&self, _: &Value) -> Result<(), String> {
        match self.mode {
            "cancel" => {
                self.handle.cancel(request().operation).unwrap();
            }
            "revoke" => self.owner.authority(2, false).unwrap(),
            "takeover" => self.owner.takeover(&key(), 2).unwrap(),
            _ => (),
        }
        Ok(())
    }
    fn execute(&self, _: &Value, abort: &AtomicBool) -> ToolResult {
        self.calls.fetch_add(1, SeqCst);
        if self.mode == "running" {
            self.handle.cancel(request().operation).unwrap();
            self.seen.store(abort.load(SeqCst), SeqCst);
        }
        ToolResult::Success {
            text: "output".into(),
            terminate: false,
        }
    }
}
fn at_boundary(mode: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let o = owner(dir.path());
    let h = o.session(SessionSpec::Create(key())).unwrap();
    let driver = Boundary {
        owner: o,
        handle: h.clone(),
        mode,
        calls: AtomicUsize::default(),
        seen: AtomicBool::default(),
    };
    let outcome = runtime::execute(&h, 1, request(), None, &driver);
    if mode == "running" {
        assert!(
            driver.seen.load(SeqCst),
            "ongoing tool did not observe cancellation"
        );
        assert_eq!(driver.calls.load(SeqCst), 1)
    } else {
        assert_eq!(driver.calls.load(SeqCst), 0, "effect after {mode}");
    }
    if mode == "takeover" {
        assert_eq!(outcome, Err(Error::Fenced))
    } else {
        outcome.unwrap();
        if mode == "revoke" {
            driver.owner.authority(2, true).unwrap();
        }
        let OperationState::Terminal { result, .. } = h.lookup(request().operation).unwrap() else {
            panic!("not drained")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["cancelled"],
            true
        );
    }
}
#[test]
fn late_provider_completion() {
    at_boundary("late")
}
#[test]
fn revoked_after_approval() {
    at_boundary("revoke")
}
#[test]
fn attempt_changed_before_use() {
    at_boundary("takeover")
}
#[test]
fn cancel_before_tool() {
    at_boundary("cancel")
}
#[test]
fn cancel_running_tool() {
    at_boundary("running")
}

#[test]
fn interrupted_dispatch_is_never_replayed() {
    let dir = tempfile::tempdir().unwrap();
    {
        let first = owner(dir.path());
        let h = first.session(SessionSpec::Create(key())).unwrap();
        let r = h.submit(request()).unwrap();
        first
            .observe(&key(), 1, &r.operation, Observation::Running)
            .unwrap();
    }
    let second = owner(dir.path());
    let h = second.session(SessionSpec::Resume(key())).unwrap();
    let driver = runtime::Offline::default();
    assert!(driver.run(&h, 1, request(), None).is_err());
    assert_eq!(driver.calls(), 0);
    assert_eq!(h.lookup(request().operation), Ok(OperationState::Uncertain));
}

#[test]
fn stale_executor_cannot_reserve_an_operation() {
    let dir = tempfile::tempdir().unwrap();
    let o = owner(dir.path());
    let h = o.session(SessionSpec::Create(key())).unwrap();
    o.takeover(&key(), 2).unwrap();
    let fixture = runtime::Offline::default();
    assert_eq!(
        runtime::execute(&h, 1, request(), None, &fixture),
        Err(Error::Fenced)
    );
    assert_eq!(fixture.calls(), 0);
    assert_eq!(h.lookup(request().operation), Ok(OperationState::Absent));
    assert_eq!(h.events(Cursor(0)).unwrap().count(), 0);
    let current = runtime::execute(&h, 2, request(), None, &fixture).unwrap();
    assert_eq!(current.cursor, Cursor(1));
    assert_eq!(fixture.calls(), 1);
}
#[test]
fn current_executor_can_cancel_its_own_turn_after_takeover() {
    let dir = tempfile::tempdir().unwrap();
    let o = owner(dir.path());
    let h = o.session(SessionSpec::Create(key())).unwrap();
    o.takeover(&key(), 2).unwrap();
    let fixture = runtime::Offline::scenario("mid_cancel").unwrap();
    fixture.run(&h, 2, request(), None).unwrap();
    assert_eq!(fixture.calls(), 1);
    let kinds: Vec<_> = h
        .events(Cursor(0))
        .unwrap()
        .map(|e| e.unwrap().kind)
        .collect();
    assert_eq!(
        kinds,
        [
            EventKind::Accepted,
            EventKind::Running,
            EventKind::CancelRequested,
            EventKind::Settled,
        ]
    );
}

#[test]
fn revoked_close_preserves_durable_timeline() {
    for busy in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let o = owner(dir.path());
        let h = o.session(SessionSpec::Create(key())).unwrap();
        if busy {
            h.submit(request()).unwrap();
        }
        o.authority(1, false).unwrap();
        assert_eq!(h.close(), Err(Error::Revoked));
        drop((h, o));
        let o = owner(dir.path());
        o.authority(1, true).unwrap();
        let h = o.session(SessionSpec::Resume(key())).unwrap();
        if !busy {
            h.submit(request()).unwrap();
        }
        o.observe(&key(), 1, &request().operation, Observation::Running)
            .unwrap();
        o.observe(
            &key(),
            1,
            &request().operation,
            Observation::Settled("done".into()),
        )
        .unwrap();
        h.close().unwrap();
    }
}
