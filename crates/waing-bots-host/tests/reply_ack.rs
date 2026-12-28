#![cfg(any(target_os = "macos", target_os = "linux"))]
//! A provider that acknowledges on receipt (Slack, Discord and Lark work this way),
//! driven through the bridge. It is told an update is finished only once that
//! update's record and cursor are durable, and told again when it offers the update
//! again because the first acknowledgement was lost. Nothing runs or is sent twice.
use waing_bots_host::bridge::{Agent, Ask, Binding, Bridge, StepError};
use waing_bots_host::{open, turns::Audience::Owner};
use waing_bots_transport::{Inbound, PollError, Provider, Sender, Sent, Update};
use rusqlite::Connection;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

const NOW: i64 = 1797552000000;

/// What the provider saw, shared with the test.
#[derive(Default)]
struct Seen {
    /// Each acknowledgement: the update, and the cursor and reply states saved by then.
    acknowledged: Vec<(i64, i64, Vec<String>)>,
    posted: Vec<String>,
    /// Acknowledgements still to lose on their way to the provider.
    lose: usize,
    expire_lease: bool,
}
/// Offers every update it has not heard an acknowledgement for, on every poll.
struct OnReceipt {
    offered: Vec<Update>,
    seen: Rc<RefCell<Seen>>,
    database: PathBuf,
}
impl Provider for OnReceipt {
    fn origin(&self) -> &'static str {
        "telegram"
    }
    fn account(&self) -> &str {
        "account"
    }
    fn poll(&mut self, _: Option<i64>, _: Duration) -> Result<Vec<Update>, PollError> {
        if self.seen.borrow().expire_lease {
            Connection::open(&self.database).unwrap()
                .execute("UPDATE bot_streams SET deadline=0", []).unwrap();
        }
        Ok(self.offered.clone())
    }
    fn send(&mut self, _: &str, text: &str) -> Sent {
        let mut seen = self.seen.borrow_mut();
        seen.posted.push(text.into());
        Sent::Accepted(format!("receipt-{}", seen.posted.len()))
    }
    fn acknowledge(&mut self, id: i64) {
        // Read what is durable through a connection of its own.
        let db = Connection::open(&self.database).unwrap();
        let cursor: i64 = db
            .query_row("SELECT cursor FROM bot_streams", [], |r| r.get(0))
            .unwrap();
        let mut query = db
            .prepare("SELECT state FROM bot_replies ORDER BY id")
            .unwrap();
        let states: Vec<String> = query
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut seen = self.seen.borrow_mut();
        seen.acknowledged.push((id, cursor, states));
        if seen.lose > 0 {
            seen.lose -= 1;
        } else {
            self.offered.retain(|u| u.id != id);
        }
    }
}
fn update(id: i64, thread: &str, text: &str) -> Update {
    Update {
        id,
        message: Some(Inbound {
            event: format!("message:{id}"),
            thread: thread.into(),
            sender: Some(Sender {
                id: "42".into(),
                bot: false,
            }),
            direct: true,
            text: text.into(),
            sent_at: NOW / 1000,
        }),
    }
}
#[derive(Default)]
struct Heard(Vec<String>);
impl Agent for Heard {
    fn answer(&mut self, ask: &Ask) -> Option<String> {
        self.0.push(ask.text.into());
        Some(format!("re: {}", ask.text))
    }
}
type Shared = Rc<RefCell<Seen>>;
/// A bridge over a provider that offers `offered` and loses its first `lose`
/// acknowledgements.
fn bridge(offered: Vec<Update>, lose: usize) -> (tempfile::TempDir, Bridge<OnReceipt>, Shared) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    let seen = Rc::new(RefCell::new(Seen {
        lose,
        ..Seen::default()
    }));
    let provider = OnReceipt {
        offered,
        seen: seen.clone(),
        database: d.path().join("bots/bots.sqlite3"),
    };
    let binding = Binding {
        room: "room".into(),
        bot: "b".into(),
        host: "machine".into(),
        device: "d".into(),
        people: vec![("42".into(), "p".into())],
    };
    let b = Bridge::new(h, provider, binding, vec![], NOW).unwrap();
    (d, b, seen)
}

#[test]
fn a_grant_read_fault_does_not_acknowledge_or_advance_the_delivery() {
    let (d, mut b, seen) = bridge(vec![update(100, "42", "hello")], 0);
    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    db.execute("UPDATE members SET epoch='unreadable' WHERE actor='p'", []).unwrap();
    let mut agent = Heard::default();
    assert_eq!(b.step(&mut agent, NOW, Duration::ZERO).unwrap_err(),
        StepError::Host("storage_error".into()));
    assert!(agent.0.is_empty());
    assert!(seen.borrow().acknowledged.is_empty());
    assert_eq!(db.query_row("SELECT cursor FROM bot_streams", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
    db.execute("UPDATE members SET epoch=1 WHERE actor='p'", []).unwrap();
    b.step(&mut agent, NOW + 1, Duration::ZERO).unwrap();
    assert_eq!(agent.0, ["hello"]);
    assert_eq!(seen.borrow().acknowledged.len(), 1);
}

#[test]
fn a_lease_lost_during_poll_is_reported_before_any_turn_or_ack() {
    let (_d, mut b, seen) = bridge(vec![update(100, "42", "hello")], 0);
    seen.borrow_mut().expire_lease = true;
    let mut agent = Heard::default();
    assert_eq!(b.step(&mut agent, NOW, Duration::ZERO).unwrap_err(),
        StepError::Host("delivery_stale".into()));
    assert!(seen.borrow().acknowledged.is_empty());
    assert!(seen.borrow().posted.is_empty());
    assert!(agent.0.is_empty());
    seen.borrow_mut().expire_lease = false;
    b.step(&mut agent, NOW + 1, Duration::ZERO).unwrap();
    assert_eq!(agent.0, ["hello"]);
}

#[test]
fn a_lost_acknowledgement_is_repeated_and_nothing_runs_twice() {
    // The second is a bot's own message: refused at the gate, admitting nothing.
    let mut refused = update(101, "42", "noise");
    refused.message.as_mut().unwrap().sender.as_mut().unwrap().bot = true;
    let (_d, mut b, seen) = bridge(vec![update(100, "42", "hello"), refused], 2);
    let mut agent = Heard::default();

    b.step(&mut agent, NOW, Duration::ZERO).unwrap();
    // Each was acknowledged once, and only after its record and cursor were saved.
    assert_eq!(
        seen.borrow().acknowledged,
        [
            (100, 101, vec!["owed".to_string()]),
            (101, 102, vec!["held".to_string()]),
        ]
    );
    assert_eq!((agent.0.len(), seen.borrow().posted.len()), (1, 1));

    // Both acknowledgements were lost, so the provider offers both again.
    b.step(&mut agent, NOW + 1000, Duration::ZERO).unwrap();
    let again: Vec<i64> = seen.borrow().acknowledged[2..].iter().map(|a| a.0).collect();
    assert_eq!(again, [100, 101], "a finished update was not acknowledged again");
    assert_eq!(agent.0, ["hello"]);
    assert_eq!(seen.borrow().posted, ["re: hello"]);

    // Heard this time: nothing is offered, nothing is acknowledged.
    b.step(&mut agent, NOW + 2000, Duration::ZERO).unwrap();
    assert_eq!(seen.borrow().acknowledged.len(), 4);
    assert_eq!((agent.0.len(), seen.borrow().posted.len()), (1, 1));
}
/// Review R2-04: updates are taken in id order whatever order the provider lists
/// them in, so none ends up below the cursor unread.
#[test]
fn a_batch_listed_out_of_order_is_taken_in_id_order() {
    let offered = vec![update(201, "43", "second"), update(200, "42", "first")];
    let (_d, mut b, seen) = bridge(offered, 0);
    let mut agent = Heard::default();
    b.step(&mut agent, NOW, Duration::ZERO).unwrap();
    assert_eq!(agent.0, ["first", "second"]);
    assert_eq!(seen.borrow().posted, ["re: first", "re: second"]);
    let acknowledged: Vec<i64> = seen.borrow().acknowledged.iter().map(|a| a.0).collect();
    assert_eq!(acknowledged, [200, 201]);
}
