#![cfg(any(target_os = "macos", target_os = "linux"))]
//! W7B-K1: a stream that cannot take a message now leaves it with its provider.
//!
//! Two things answer "not now": 1,000 replies already waiting on the stream, and a
//! provider gate that could not decide. Either way nothing is written, the cursor
//! stays, the provider is not told, and the rest of the batch waits behind it. The
//! same message is taken when it is offered again, once, and other streams go on.
use waing_bots_host::bridge::{Agent, Ask, Binding, Bridge, Report, StepError};
use waing_bots_host::provider_routing::*;
use waing_bots_host::{Host, ingress::*, open, outbox::*, turns::Audience::Owner};
use waing_bots_transport::{Inbound, PollError, Provider, Sender, Sent, Update};
use waing_bots_wire::Actor;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::time::Duration;

fn host() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    (d, h)
}
fn actor(origin: &str, tenant: &str) -> Actor {
    Actor {
        bot: "b".into(),
        grant_revision: 1,
        host: "machine".into(),
        origin: origin.into(),
        person: "p".into(),
        policy_revision: 1,
        role: "member".into(),
        tenant: tenant.into(),
    }
}
/// A relay event in its own thread, so no two join into one turn.
fn event(id: &str) -> Event<'_> {
    Event {
        actor: actor("slack", "team"),
        room: "room",
        account: "acct",
        installation: "app",
        device: "d",
        thread: id,
        id,
        body: "hello",
        expires: 20000,
    }
}
const SEND: Message = Message::Slack {
    muted: false,
    mentioned: false,
    app: false,
    via: false,
    resume: false,
};
fn at<'a>(e: &'a Event<'a>, m: Message<'a>, offset: i64, now: i64) -> Delivery<'a> {
    Delivery {
        event: e,
        current: e,
        message: m,
        offset,
        now,
    }
}
fn claim<'a>(h: &'a Host, e: &Event, now: i64) -> Poll<'a> {
    Poll::claim(h, e, Order::Contiguous, now, now + 100)
        .unwrap()
        .unwrap()
}
/// Hand each delivery off, noting which events reached the hand-off.
fn hand_off(p: &mut Poll, batch: &[Delivery], handed: &mut Vec<String>) -> Vec<Step> {
    let (steps, fault) = p.deliver_all(batch, |e| {
        handed.push(e.id.into());
        Submission::Accepted(format!("receipt-{}", e.id))
    });
    assert_eq!(fault.map(|f| f.code), None);
    steps
}
/// Whether each step admitted its event and delivered that event's own reply.
fn delivered(steps: &[Step], ids: &[&str]) -> bool {
    steps.len() == ids.len()
        && steps.iter().zip(ids).all(|(step, id)| {
            matches!(step, Step::Done(Ack::Received(_), Some(Reply::Delivered(receipt)))
                if *receipt == format!("receipt-{id}"))
        })
}
/// Another stream of the same host and bot.
fn elsewhere() -> Event<'static> {
    Event {
        account: "acct-2",
        ..event("elsewhere")
    }
}

/// Cause 1: 1,000 replies wait on the stream.
#[test]
fn a_full_stream_leaves_the_message_with_its_provider_and_takes_it_once_there_is_room() {
    let (_d, h) = host();
    let ids: Vec<String> = (0..1000).map(|i| format!("old-{i}")).collect();
    for id in &ids {
        let e = event(id);
        assert!(matches!(
            h.receive(&e, &e, 1, Gate::Ready).unwrap(),
            Ack::Received(_)
        ));
    }
    let mut p = claim(&h, &event("first"), 1);
    let (first, second) = (event("first"), event("second"));
    let batch = [at(&first, SEND, 0, 1), at(&second, SEND, 1, 1)];
    let mut handed = vec![];

    // Not taken: nothing handed off, nothing written, the cursor stays, and the
    // delivery behind it is not looked at.
    assert_eq!(hand_off(&mut p, &batch, &mut handed), [Step::Unavailable]);
    assert!(handed.is_empty());
    assert_eq!(p.cursor().unwrap(), 0);
    assert_eq!(h.reply_records(&first).unwrap().len(), 1000);
    // The provider is told nothing, so it offers the message again.
    let mut told = 0;
    let step = p
        .with_ack(
            batch[0],
            || unreachable!("nothing may be handed off"),
            |_| told += 1,
        )
        .unwrap();
    assert_eq!((step, told, p.cursor().unwrap()), (Step::Unavailable, 0, 0));

    // A stuck stream stops no other stream.
    let other = elsewhere();
    let mut q = claim(&h, &other, 1);
    let step = q
        .deliver(at(&other, SEND, 0, 1), || {
            Submission::Accepted("receipt-elsewhere".into())
        })
        .unwrap();
    assert!(delivered(&[step], &["elsewhere"]));

    // One waiting reply goes out. The same deliveries, offered again, are taken.
    let old = event(&ids[0]);
    h.submit(&old, &old, 1, || Submission::Accepted("r".into()))
        .unwrap();
    let steps = hand_off(&mut p, &batch, &mut handed);
    assert!(delivered(&steps, &["first", "second"]), "{steps:?}");
    assert_eq!(p.cursor().unwrap(), 2);
    // Offered a third time, each reads its record and nothing is handed off again.
    assert!(hand_off(&mut p, &batch, &mut handed).is_empty());
    let again = p
        .deliver(batch[0], || unreachable!("handed off twice"))
        .unwrap();
    assert!(
        matches!(&again, Step::Done(Ack::Duplicate(_), Some(Reply::Delivered(receipt)))
            if receipt == "receipt-first"),
        "{again:?}"
    );
    assert_eq!(handed, ["first", "second"]);
}

/// Cause 2: the provider's gate could not decide.
#[test]
fn a_gate_that_cannot_decide_leaves_the_message_with_its_provider_and_takes_it_once_it_can() {
    let (_d, h) = host();
    let mut p = claim(&h, &event("first"), 1);
    let (first, second) = (event("first"), event("second"));
    let undecided = [
        at(&first, Message::Decided(Gate::Unavailable), 0, 1),
        at(&second, SEND, 1, 1),
    ];
    let mut handed = vec![];

    assert_eq!(
        hand_off(&mut p, &undecided, &mut handed),
        [Step::Unavailable]
    );
    assert!(handed.is_empty());
    assert_eq!(p.cursor().unwrap(), 0);
    assert_eq!(h.reply_records(&first).unwrap().len(), 0);
    let mut told = 0;
    let step = p
        .with_ack(
            undecided[0],
            || unreachable!("nothing may be handed off"),
            |_| told += 1,
        )
        .unwrap();
    assert_eq!((step, told, p.cursor().unwrap()), (Step::Unavailable, 0, 0));

    // A stuck stream stops no other stream.
    let other = elsewhere();
    let mut q = claim(&h, &other, 1);
    let step = q
        .deliver(at(&other, SEND, 0, 1), || {
            Submission::Accepted("receipt-elsewhere".into())
        })
        .unwrap();
    assert!(delivered(&[step], &["elsewhere"]));

    // Offered after one second of backoff, and this time the gate decides.
    let mut p = Poll::take(&h, &first, Order::Contiguous, 1001, 2001).unwrap();
    let decided = [
        at(&first, Message::Decided(Gate::Ready), 0, 1001),
        at(&second, SEND, 1, 1001),
    ];
    let steps = hand_off(&mut p, &decided, &mut handed);
    assert!(delivered(&steps, &["first", "second"]), "{steps:?}");
    assert_eq!(p.cursor().unwrap(), 2);
    assert!(hand_off(&mut p, &decided, &mut handed).is_empty());
    assert_eq!(handed, ["first", "second"]);
}

/// Even a message that would normally join the first turn has to wait behind
/// another thread whose gate is unavailable.
#[test]
fn a_turn_cannot_read_past_an_unavailable_gate_in_another_thread() {
    let (_d, h) = host();
    let first = event("first");
    let middle = event("middle");
    let last = Event {
        thread: first.thread,
        body: "later",
        ..event("last")
    };
    let mut p = claim(&h, &first, 1);
    let batch = [
        at(&first, SEND, 0, 1),
        at(&middle, Message::Decided(Gate::Unavailable), 1, 1),
        at(&last, SEND, 2, 1),
    ];
    let mut turns = vec![];
    let mut confirmations = vec![];
    let (steps, err) = p.answer_all(
        &batch,
        |_, text| {
            turns.push(text.to_owned());
            Some("answer".into())
        },
        |d, _| confirmations.push(d.offset),
    );
    assert!(err.is_none());
    assert_eq!(turns, ["hello"]);
    assert_eq!(steps.last(), Some(&Step::Unavailable));
    assert_eq!(p.cursor().unwrap(), 1);
    assert_eq!(confirmations, [0, 0]);
    let ready = [at(&middle, SEND, 1, 2), batch[2]];
    let mut handed = vec![];
    assert!(delivered(
        &hand_off(&mut p, &ready, &mut handed),
        &["middle", "last"]
    ));
}

/// What bounds the wait: the message's own deadline. Past it the message is refused
/// as any late message is, and the stream moves on.
#[test]
fn a_message_that_waits_past_its_deadline_is_refused_and_the_stream_moves_on() {
    let (_d, h) = host();
    // 10 s before `first` expires is too late to admit and answer it.
    let now = 10001;
    let mut p = claim(&h, &event("first"), now);
    let first = event("first");
    let second = Event {
        expires: 40000,
        ..event("second")
    };
    let batch = [
        at(&first, Message::Decided(Gate::Unavailable), 0, now),
        at(&second, SEND, 1, now),
    ];
    let mut handed = vec![];
    let steps = hand_off(&mut p, &batch, &mut handed);
    assert_eq!(steps.first(), Some(&Step::Done(Ack::Expired, None)));
    assert!(delivered(&steps[1..], &["second"]), "{steps:?}");
    assert_eq!(
        (p.cursor().unwrap(), handed),
        (2, vec!["second".to_string()])
    );
}

const NOW: i64 = 1797552000000;

/// What the provider saw, shared with the test.
#[derive(Default)]
struct Line {
    offered: Vec<Update>,
    /// The `after` of each poll: what the host said it had finished.
    polls: Vec<Option<i64>>,
    acknowledged: Vec<i64>,
    posted: Vec<String>,
    /// How many more sends get through. The rest never leave the machine.
    sends_left: usize,
}
/// Offers every update the host has not finished, on every poll.
struct Wire(Rc<RefCell<Line>>);
impl Provider for Wire {
    fn origin(&self) -> &'static str {
        "telegram"
    }
    fn account(&self) -> &str {
        "account"
    }
    fn poll(&mut self, after: Option<i64>, _: Duration) -> Result<Vec<Update>, PollError> {
        let mut line = self.0.borrow_mut();
        line.polls.push(after);
        Ok(line
            .offered
            .iter()
            .filter(|u| after.is_none_or(|a| u.id > a))
            .cloned()
            .collect())
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        let mut line = self.0.borrow_mut();
        if thread == "earlier" || line.sends_left == 0 {
            return Sent::NotSent;
        }
        line.sends_left -= 1;
        line.posted.push(text.into());
        Sent::Accepted(format!("receipt-{}", line.posted.len()))
    }
    fn acknowledge(&mut self, id: i64) {
        self.0.borrow_mut().acknowledged.push(id);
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
/// A send the bridge's stream admitted earlier, in a thread of its own.
fn earlier(id: &str) -> Event<'_> {
    Event {
        actor: actor("telegram", "account"),
        room: "room",
        account: "account",
        installation: "long-poll",
        device: "d",
        thread: "earlier",
        id,
        body: "earlier",
        expires: NOW + 86_400_000,
    }
}

/// Through the bridge, as the serve loop drives it: while 1,000 replies wait, a new
/// message starts no turn and is not acknowledged, and each step says so. When a
/// reply has gone out the message is taken, answered once and acknowledged.
#[test]
fn a_backed_up_bridge_waits_then_answers_the_message_once() {
    let (_d, h) = host();
    // 999 replies already wait on the bridge's stream.
    let ids: Vec<String> = (0..999).map(|i| format!("earlier-{i}")).collect();
    for id in &ids {
        let e = earlier(id);
        assert!(matches!(
            h.receive(&e, &e, NOW, Gate::Ready).unwrap(),
            Ack::Received(_)
        ));
        assert_eq!(
            h.answer(&e, &e, NOW, |_| Some("ready".into())).unwrap(),
            Reply::Held
        );
    }
    let line = Rc::new(RefCell::new(Line::default()));
    let binding = Binding {
        room: "room".into(),
        bot: "b".into(),
        host: "machine".into(),
        device: "d".into(),
        people: vec![("42".into(), "p".into())],
    };
    let mut b = Bridge::new(h, Wire(line.clone()), binding, vec![], NOW).unwrap();
    let mut agent = Heard::default();
    let stuck: Result<Report, StepError> = Err(StepError::Host("delivery_unavailable".into()));

    // The first turn fills the last slot. It must not read message 3 from
    // its thread across message 2, which needs its own slot.
    line.borrow_mut().offered.extend([
        update(1, "A", "one"),
        update(2, "B", "two"),
        update(3, "A", "three"),
    ]);
    // Initial poll and two retries after 1 and 2 seconds.
    for elapsed in [0, 1000, 3000] {
        assert_eq!(b.step(&mut agent, NOW + elapsed, Duration::ZERO), stuck);
        assert_eq!(agent.0, ["one"]);
        assert_eq!(line.borrow().acknowledged, [1]);
        let records = b.replies().unwrap();
        assert_eq!(records.len(), 1000);
        assert!(records.iter().all(|(_, reply)| *reply == Reply::Held));
    }
    assert_eq!(line.borrow().polls, [None, Some(1), Some(1)]);
    assert!(line.borrow().posted.is_empty());

    // A tick drains one answer between polls. The next message takes the
    // freed slot and leaves the third with the provider until the next poll.
    line.borrow_mut().sends_left = 3;
    b.tick(&mut agent, NOW + 4000).unwrap();
    assert_eq!(line.borrow().posted, ["re: one"]);
    assert_eq!(b.step(&mut agent, NOW + 7000, Duration::ZERO), stuck);
    assert_eq!(agent.0, ["one", "two"]);
    assert_eq!(line.borrow().acknowledged, [1, 2]);
    b.step(&mut agent, NOW + 15000, Duration::ZERO).unwrap();
    b.step(&mut agent, NOW + 16000, Duration::ZERO).unwrap();
    assert_eq!(
        line.borrow().polls,
        [None, Some(1), Some(1), Some(1), Some(2), Some(3)]
    );
    assert_eq!(agent.0, ["one", "two", "three"]);
    assert_eq!(line.borrow().posted, ["re: one", "re: two", "re: three"]);
    assert_eq!(line.borrow().acknowledged, [1, 2, 3]);
}
