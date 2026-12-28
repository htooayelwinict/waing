#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Host-side witness for plan H–J's `op-17` restart example.
//!
//! The reply owed by an admitted operation is queued with its stream cursor,
//! reopened, and then denied because the member's grant was revoked before the
//! held answer could be sent. Duplicate ingress runs no new turn and dispatches
//! nothing, and the existing admission and cursor stay unchanged. Core snapshot
//! and model-change races are not covered here.
use waing_bots_host::outbox::{Owed, Reply, Submission};
use waing_bots_host::provider_routing::{Confirmation, Delivery, Message, Order, Poll, Step};
use waing_bots_host::{Host, ingress::*, open, turns::Audience::Owner};
use waing_bots_wire::Actor;
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;

fn setup() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    (d, h)
}
fn event() -> Event<'static> {
    Event {
        actor: Actor {
            bot: "b".into(),
            grant_revision: 1,
            host: "machine".into(),
            origin: "slack".into(),
            person: "p".into(),
            policy_revision: 1,
            role: "member".into(),
            tenant: "team".into(),
        },
        room: "room",
        account: "acct",
        installation: "app",
        device: "d",
        thread: "thread",
        id: "op-17",
        body: "read the synthetic note",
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
fn poll(h: &Host, now: i64) -> Poll<'_> {
    Poll::claim(h, &event(), Order::Contiguous, now, now + 100)
        .unwrap()
        .unwrap()
}
fn at<'a>(e: &'a Event<'a>, m: Message<'a>, offset: i64, now: i64) -> Delivery<'a> {
    Delivery {
        event: e,
        current: e,
        message: m,
        offset,
        now,
    }
}

#[test]
fn a_queued_reply_is_denied_after_reopen_and_revocation_without_replay() {
    let (d, h) = setup();
    let e = event();

    // Admission commits the owed reply and cursor before the provider is told.
    let mut p = poll(&h, 1);
    let mut durable = vec![];
    let step = p
        .with_ack(
            at(&e, SEND, 0, 1),
            || Submission::Held("answer".into()),
            |c| {
                if let Confirmation::Received(Ack::Received(seq)) = c {
                    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
                    let cursor: i64 = db
                        .query_row("SELECT cursor FROM bot_streams", [], |r| r.get(0))
                        .unwrap();
                    let state: String = db
                        .query_row("SELECT state FROM bot_replies", [], |r| r.get(0))
                        .unwrap();
                    durable.push((*seq, cursor, state));
                }
            },
        )
        .unwrap();
    assert_eq!(step, Step::Done(Ack::Received(1), Some(Reply::Held)));
    assert_eq!(durable, [(1, 1, "owed".to_string())]);
    assert_eq!(p.cursor().unwrap(), 1);
    drop(p);
    drop(h);

    // Reopen: the held answer survives its process. Revoke the member before the
    // drain can dispatch it.
    let h = open(d.path()).unwrap();
    assert_eq!(
        h.reply_records(&e).unwrap(),
        [Owed {
            event: "op-17".into(),
            reply: Reply::Held,
            text: Some("answer".into()),
        }]
    );
    h.membership("room", &Owner, "p", false, 2).unwrap();
    let mut sent = vec![];
    let (settled, error) = h.drain_replies(&e, 3, |held| {
        sent.push(held.body.clone());
        Submission::Accepted("receipt".into())
    });
    assert!(error.is_none());
    assert_eq!(settled, [(1, Reply::Denied)]);
    assert!(sent.is_empty(), "the revoked grant dispatched the answer");
    assert_eq!(
        h.reply_records(&e).unwrap(),
        [Owed {
            event: "op-17".into(),
            reply: Reply::Denied,
            text: None,
        }]
    );

    // The provider lost the acknowledgement and offers the same delivery again.
    // It is answered from the record: no second turn, no hand-off, no cursor move.
    let mut p = poll(&h, 200);
    assert_eq!(p.cursor().unwrap(), 1);
    let mut turns = 0;
    let (steps, error) = p.answer_all(
        &[at(&e, SEND, 0, 200)],
        |_, _| {
            turns += 1;
            Some("again".into())
        },
        |_, _| (),
    );
    assert!(error.is_none());
    assert!(steps.is_empty());
    assert_eq!(turns, 0, "duplicate ingress ran a second turn");
    let replay = p
        .deliver(at(&e, SEND, 0, 201), || {
            panic!("duplicate ingress dispatched the denied reply")
        })
        .unwrap();
    assert_eq!(replay, Step::Done(Ack::Duplicate(1), Some(Reply::Denied)));
    assert_eq!(p.cursor().unwrap(), 1);

    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    let (inbox, replies, cursor): (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM bot_inbox),
                    (SELECT count(*) FROM bot_replies),
                    (SELECT cursor FROM bot_streams)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((inbox, replies, cursor), (1, 1, 1));
}
