use std::{
    future::Future,
    task::{Context, Poll, Waker},
};
use waing_host::{
    Config, Cursor, Error, OperationId, Sdk, SessionId, SessionKey, SessionSpec, Turn, TurnRequest,
};

fn run<T>(f: impl Future<Output = T>) -> T {
    match std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("local operation blocked"),
    }
}
fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    }
}
fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new("session").unwrap(),
        generation: 1,
    }
}
fn request(text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("op1").unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}
#[test]
fn facade_and_core_share_one_writer() {
    let dir = tempfile::tempdir().unwrap();
    let receipt = {
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let facade = sdk.local_session(SessionSpec::Create(key())).unwrap();
        let core: &waing_core::Session = facade.as_core();
        let receipt = run(core.submit(request("first"))).unwrap();
        assert_eq!(run(facade.submit(request("first"))), Ok(receipt.clone()));
        assert_eq!(
            run(facade.submit(request("changed"))),
            Err(Error::OperationConflict)
        );
        assert_eq!(run(core.events(Cursor(0))).unwrap().count(), 1);
        assert_eq!(core.epoch(), facade.epoch());
        receipt
    };
    {
        let core = waing_core::Sdk::persistent(dir.path(), config()).unwrap();
        let resumed = core.local_session(SessionSpec::Resume(key())).unwrap();
        assert_eq!(run(resumed.submit(request("first"))), Ok(receipt.clone()));
        let token = resumed.token(Cursor(0), 10).unwrap();
        assert_eq!(run(resumed.resume(token)).unwrap().next, receipt.cursor);
    }
    let legacy = Sdk::persistent(dir.path(), config()).unwrap();
    let resumed = legacy.local_session(SessionSpec::Resume(key())).unwrap();
    assert_eq!(run(resumed.submit(request("first"))), Ok(receipt));
}
