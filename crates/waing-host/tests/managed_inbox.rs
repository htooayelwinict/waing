use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool, mpsc};
use std::thread;
use std::time::Duration;
use waing_host::{
    contracts::{
        Config, Error, Handle, Message, OperationId, OperationState, Owner, SessionId, SessionKey,
        SessionSpec, Turn, TurnRequest,
    },
    r#loop::{LoopEvent, Response, ToolResult},
    runtime::{Driver, Inbox, Model, Tools},
};

#[derive(Default)]
struct ModelRequests(Mutex<Vec<Vec<String>>>);

impl Model for ModelRequests {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        self.0.lock().unwrap().push(user_texts(history));
        Response {
            message: serde_json::from_value(json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "answer"}],
                "stop_reason": "stop",
            }))
            .unwrap(),
            events: vec!["start", "done"],
        }
    }
}

struct NoTools;

impl Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("no tools".into())
    }

    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!("unexpected tool call");
    }
}

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role == "user")
        .map(Message::text)
        .collect()
}

fn handle() -> Handle {
    Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
    .session(SessionSpec::Create(SessionKey {
        id: SessionId::new("session").unwrap(),
        generation: 1,
    }))
    .unwrap()
}

fn prompt() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("prompt").unwrap(),
        turn: Turn::Prompt {
            text: "prompt".into(),
            images: vec![],
        },
    }
}

fn with_live_reservation(driver: &Driver<'_>, handle: &Handle, caller: impl FnOnce()) {
    let (reserved, selected) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let timeout = Duration::from_secs(10);
    thread::scope(move |scope| {
        let worker = scope.spawn(move || {
            let resume = Mutex::new(resume);
            let observer = |event: &LoopEvent| {
                // The loop selects the first batch before emitting turn_start.
                if event.kind == "turn_start" {
                    reserved.send(()).unwrap();
                    resume.lock().unwrap().recv_timeout(timeout).unwrap();
                }
            };
            driver.run_observed(handle, 1, prompt(), None, |_| {}, &observer)
        });
        selected.recv_timeout(timeout).unwrap();
        caller();
        release.send(()).unwrap();
        worker
            .join()
            .expect("a concurrent clear must not invalidate the reservation")
            .unwrap();
    });
}

fn check_drain(steer_all: bool, cancel: bool) {
    let inbox = Inbox::terminal();
    let sender = inbox.clone();
    sender.try_steer("first".into()).unwrap();
    sender.try_steer("second".into()).unwrap();
    sender.follow_up("follow up");
    let model = ModelRequests::default();
    let mut driver = Driver::new(&model, &NoTools);
    driver.inbox = Some(&inbox);
    driver.limit = Some(1);
    driver.steer_all = steer_all;
    let handle = handle();
    let operation = prompt().operation;
    let mut drained_live = None;
    with_live_reservation(&driver, &handle, || {
        if cancel {
            sender.close();
            handle.cancel(operation.clone()).unwrap();
        }
        drained_live = Some(sender.clear());
    });

    assert_eq!(drained_live.unwrap(), (vec![], vec![]));
    let OperationState::Terminal { result, .. } = handle.lookup(operation).unwrap() else {
        panic!("operation did not settle");
    };
    let record: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(record["cancelled"], cancel);
    let transcript: Vec<Message> = serde_json::from_value(record["transcript"].clone()).unwrap();
    let (delivered, unread) = match (cancel, steer_all) {
        (true, _) => (vec!["prompt"], vec!["first", "second"]),
        (false, true) => (vec!["prompt", "first", "second"], vec![]),
        (false, false) => (vec!["prompt", "first"], vec!["second"]),
    };
    assert_eq!(user_texts(&transcript), delivered);
    let requests = model.0.lock().unwrap();
    if cancel {
        assert!(requests.is_empty());
    } else {
        assert_eq!(requests.as_slice(), [delivered]);
    }
    let (steering, follow_up) = sender.clear();
    assert_eq!(steering, unread);
    assert_eq!(follow_up, ["follow up"]);
    assert!(sender.is_empty());
    assert_eq!(sender.clear(), (vec![], vec![]));
    assert_eq!(sender.try_steer("late".into()), Err("late".into()));
}

#[test]
fn a_live_direct_drain_preserves_the_selected_prefix_and_unread_tail() {
    check_drain(false, false);
}

#[test]
fn a_live_direct_drain_preserves_the_entire_selected_batch() {
    check_drain(true, false);
}

#[test]
fn a_live_direct_drain_defers_an_abandoned_batch_until_join() {
    check_drain(true, true);
}

#[test]
fn a_competing_driver_cannot_take_or_close_the_live_inbox() {
    let inbox = Inbox::terminal();
    inbox.try_steer("first".into()).unwrap();
    let model = ModelRequests::default();
    let mut driver = Driver::new(&model, &NoTools);
    driver.inbox = Some(&inbox);
    driver.limit = Some(1);
    let first = handle();
    let second = handle();
    let mut competing = None;
    let mut late = None;
    with_live_reservation(&driver, &first, || {
        competing = Some(driver.run(&second, 1, prompt(), None));
        late = Some(inbox.try_steer("second".into()));
    });
    assert_eq!(competing.unwrap(), Err(Error::Unavailable));
    assert_eq!(
        second.lookup(prompt().operation).unwrap(),
        OperationState::Absent
    );
    assert_eq!(late.unwrap(), Ok(()));
    assert_eq!(*model.0.lock().unwrap(), [vec!["prompt", "first"]]);
    assert_eq!(inbox.clear(), (vec!["second".into()], vec![]));
}

#[test]
fn a_legacy_inbox_can_still_be_drained_while_a_driver_is_live() {
    let inbox = Inbox::default();
    inbox.follow_up("unselected");
    let model = ModelRequests::default();
    let mut driver = Driver::new(&model, &NoTools);
    driver.inbox = Some(&inbox);
    driver.limit = Some(1);
    with_live_reservation(&driver, &handle(), || {
        assert_eq!(inbox.clear(), (vec![], vec!["unselected".into()]));
    });
    inbox.try_steer("next".into()).unwrap();
    assert_eq!(inbox.clear(), (vec!["next".into()], vec![]));
}
