#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::provider_routing::*;
use waing_bots_host::{Host, ingress::*, open, outbox::*, turns::Audience::Owner};
use waing_bots_wire::Actor;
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
        id: "e",
        body: "hello",
        expires: 20000,
    }
}
use rusqlite::Connection;

fn claim<'a>(_: &tempfile::TempDir, h: &'a Host, e: &Event, now: i64) -> Option<Poll<'a>> {
    Poll::claim(h, e, Order::Contiguous, now, now + 100).unwrap()
}
const SEND: Message = Message::Slack {
    muted: false,
    mentioned: false,
    app: false,
    via: false,
    resume: false,
};
fn route(p: &mut Poll, e: &Event, current: &Event, m: Message, offset: i64, now: i64) -> Step {
    p.deliver(
        Delivery {
            event: e,
            current,
            message: m,
            offset,
            now,
        },
        || Submission::Accepted("r".into()),
    )
    .unwrap()
}
fn admitted(seq: i64) -> Step {
    Step::Done(Ack::Received(seq), Some(Reply::Delivered("r".into())))
}
fn denied() -> Step {
    Step::Done(Ack::Denied, None)
}
fn group(origin: &str, rows: &[(Message, bool)]) {
    let (d, h) = setup();
    let mut current = event();
    current.actor.origin = origin.into();
    let mut p = claim(&d, &h, &current, 0).unwrap();
    let mut seq = 0;
    for (i, &(m, allowed)) in rows.iter().enumerate() {
        let id = i.to_string();
        let mut e = Event { id: &id, ..event() };
        e.actor.origin = origin.into();
        let got = route(&mut p, &e, &current, m, i as i64, 1);
        let want = if allowed {
            seq += 1;
            admitted(seq)
        } else {
            denied()
        };
        assert_eq!(got, want, "{m:?}");
    }
    assert_eq!(h.pending("room", &Owner).unwrap().len(), seq as usize);
}
#[test]
fn telegram_group() {
    let tg = |addressed, bound, age_secs, bot| Message::Telegram {
        addressed,
        bound,
        age_secs,
        bot,
    };
    group(
        "telegram",
        &[
            (tg(false, false, 0, false), false),
            (tg(true, false, 1801, false), false),
            (tg(true, false, 0, true), false),
            (tg(true, false, 1800, false), true),
            (tg(false, true, 1, false), true),
        ],
    );
}
#[test]
fn lark_group() {
    let l = |app, mentioned, bound, user| Message::Lark {
        app,
        mentioned,
        bound,
        user,
    };
    group(
        "lark",
        &[
            (l("wrong", true, false, true), false),
            (l("app", false, false, true), false),
            (l("app", true, false, false), false),
            (l("app", true, false, true), true),
            (l("app", false, true, true), true),
        ],
    );
}
#[test]
fn slack_thread() {
    let s = |app, via, mentioned, resume| Message::Slack {
        muted: true,
        mentioned,
        app,
        via,
        resume,
    };
    group(
        "slack",
        &[
            (s(true, false, true, false), false),
            (s(false, true, true, false), false),
            (s(false, false, false, false), false),
            (s(false, false, true, false), true),
            (s(false, false, false, true), true),
        ],
    );
}
#[test]
fn ordered_restart() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let second = Event {
        id: "two",
        body: "next",
        ..event()
    };
    assert_eq!(route(&mut p, &second, &event(), SEND, 1, 1), Step::Deferred);
    assert_eq!(route(&mut p, &event(), &event(), SEND, 0, 1), admitted(1));
    drop(p);
    drop(h);
    let h = open(d.path()).unwrap();
    let mut p = claim(&d, &h, &event(), 100).unwrap();
    assert_eq!(p.cursor().unwrap(), 1);
    // D1: a redelivery below the cursor is finished; it answers from its record.
    assert_eq!(
        route(&mut p, &event(), &event(), SEND, 0, 101),
        Step::Done(Ack::Duplicate(1), Some(Reply::Delivered("r".into())))
    );
    assert_eq!(route(&mut p, &second, &event(), SEND, 1, 101), admitted(2));
    assert_eq!(p.cursor().unwrap(), 2);
    assert_eq!(
        h.pending("room", &Owner).unwrap(),
        [(1, "hello".into()), (2, "next".into())]
    );
}
#[test]
fn ownership() {
    let (d, h) = setup();
    let mut old = claim(&d, &h, &event(), 0).unwrap();
    assert!(claim(&d, &h, &event(), 99).is_none());
    let mut new = claim(&d, &h, &event(), 100).unwrap();
    assert_eq!(
        route(&mut old, &event(), &event(), SEND, 0, 99),
        Step::Stale
    );
    assert_eq!(
        route(&mut new, &event(), &event(), SEND, 0, 200),
        Step::Stale
    );
    assert!(h.pending("room", &Owner).unwrap().is_empty());
}
#[test]
fn binding_change() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let changed = Event {
        account: "new",
        ..event()
    };
    assert_eq!(route(&mut p, &changed, &changed, SEND, 0, 1), Step::Stale);
    assert_eq!(route(&mut p, &event(), &changed, SEND, 0, 1), denied());
    assert_eq!(p.cursor().unwrap(), 1);
    assert!(h.pending("room", &Owner).unwrap().is_empty());
}
#[test]
fn revoked() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    h.membership("room", &Owner, "p", false, 1).unwrap();
    assert_eq!(route(&mut p, &event(), &event(), SEND, 0, 1), denied());
    assert_eq!(p.cursor().unwrap(), 1);
    assert!(h.pending("room", &Owner).unwrap().is_empty());
}
fn restart(submission: Submission, want: Reply) {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let mut calls = 0;
    let got = p
        .deliver(
            Delivery {
                event: &event(),
                current: &event(),
                message: SEND,
                offset: 0,
                now: 1,
            },
            || {
                calls += 1;
                submission
            },
        )
        .unwrap();
    let unknown = want == Reply::Unknown;
    assert_eq!(got, Step::Done(Ack::Received(1), Some(want)));
    // WP7b D1: the cursor moved with the record, before any acknowledgement.
    assert_eq!(p.cursor().unwrap(), 1);
    drop(p);
    drop(h);
    let h = open(d.path()).unwrap();
    let mut p = claim(&d, &h, &event(), 100).unwrap();
    let other = Event {
        id: "substitute",
        ..event()
    };
    assert_eq!(
        route(&mut p, &other, &event(), SEND, 0, 101),
        Step::Conflict
    );
    let got = p
        .deliver(
            Delivery {
                event: &event(),
                current: &event(),
                message: SEND,
                offset: 0,
                now: 101,
            },
            || {
                calls += 1;
                Submission::Refused
            },
        )
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(p.cursor().unwrap(), 1);
    assert_eq!(h.pending("room", &Owner).unwrap().len(), 1);
    assert_eq!(unknown, matches!(got, Step::Done(_, Some(Reply::Unknown))));
    match got {
        Step::Done(Ack::Duplicate(1), Some(Reply::Unknown)) => assert_eq!(
            h.confirm_reply(&event(), "proof").unwrap(),
            Reply::Delivered("proof".into())
        ),
        _ => assert_eq!(
            got,
            Step::Done(Ack::Duplicate(1), Some(Reply::Delivered("r".into())))
        ),
    }
}
#[test]
fn lost_ack() {
    restart(
        Submission::Accepted("r".into()),
        Reply::Delivered("r".into()),
    )
}
#[test]
fn uncertain() {
    restart(Submission::Unknown, Reply::Unknown)
}
#[test]
fn telegram_dm() {
    let dm = |age_secs| Message::TelegramDm {
        age_secs,
        bot: false,
    };
    group("telegram", &[(dm(86401), false), (dm(86400), true)]);
    let (d, h) = setup();
    let mut e = Event {
        body: "/start",
        ..event()
    };
    e.actor.origin = "telegram".into();
    let mut p = claim(&d, &h, &e, 0).unwrap();
    assert_eq!(route(&mut p, &e, &e, dm(0), 0, 1), denied());
}
#[test]
fn lark_dm() {
    let dm = |sender| Message::LarkDm {
        app: "app",
        sender,
        bot: "self",
    };
    group("lark", &[(dm("self"), false), (dm("p"), true)]);
}
#[test]
fn confirmations() {
    use std::cell::RefCell;
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let trace = RefCell::new(vec![]);
    let e = event();
    let mut delivery = Delivery {
        event: &e,
        current: &e,
        message: SEND,
        offset: 0,
        now: 1,
    };
    let ack = |step: Confirmation<'_>| {
        trace.borrow_mut().push(match step {
            Confirmation::Received(Ack::Received(1)) => "received",
            Confirmation::Done(Step::Done(Ack::Received(1), Some(Reply::Delivered(r))))
                if r == "r" =>
            {
                "done"
            }
            Confirmation::Done(Step::Done(Ack::Denied, None)) => "refused",
            _ => "unexpected",
        });
    };
    p.with_ack(
        delivery,
        || {
            trace.borrow_mut().push("reply");
            Submission::Accepted("r".into())
        },
        ack,
    )
    .unwrap();
    assert_eq!(*trace.borrow(), ["received", "reply", "done"]);
    // WP7b D1: the cursor is saved before the provider hears anything, whatever it
    // answers.
    assert_eq!(p.cursor().unwrap(), 1);
    trace.borrow_mut().clear();
    let changed = Event {
        device: "other",
        ..event()
    };
    delivery.current = &changed;
    delivery.offset = 1;
    p.with_ack(delivery, || panic!("denied"), ack).unwrap();
    assert_eq!(*trace.borrow(), ["refused"]);
}
#[test]
fn interrupted_pickup() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let mut picked = false;
    let mut sends = 0;
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        p.with_ack(
            Delivery {
                event: &event(),
                current: &event(),
                message: SEND,
                offset: 0,
                now: 1,
            },
            || {
                sends += 1;
                Submission::Refused
            },
            |ack| {
                picked = matches!(ack, Confirmation::Received(Ack::Received(1)));
                panic!("synthetic shutdown")
            },
        )
        .unwrap();
    }));
    assert!(interrupted.is_err() && picked);
    drop(p);
    drop(h);
    let h = open(d.path()).unwrap();
    let mut p = claim(&d, &h, &event(), 100).unwrap();
    let result = p
        .deliver(
            Delivery {
                event: &event(),
                current: &event(),
                message: SEND,
                offset: 0,
                now: 101,
            },
            || {
                sends += 1;
                Submission::Refused
            },
        )
        .unwrap();
    assert_eq!(sends, 0);
    // WP7b D2: nothing was handed off before the shutdown, and the record says so.
    assert_eq!(result, Step::Done(Ack::Duplicate(1), Some(Reply::NotSent)));
    assert_eq!(p.cursor().unwrap(), 1);
}
/// Integrator item 1: a provider may offer a batch again from before the saved
/// cursor. What the stream already finished must not hold back what follows it.
#[test]
fn finished_offsets_are_not_offered_again() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    assert_eq!(route(&mut p, &event(), &event(), SEND, 0, 1), admitted(1));
    let second = Event {
        id: "two",
        body: "next",
        ..event()
    };
    let (first, current) = (event(), event());
    let at = |e, offset| Delivery {
        event: e,
        current: &current,
        message: SEND,
        offset,
        now: 2,
    };
    let mut sends = 0;
    let (steps, error) = p.deliver_all(&[at(&first, 0), at(&second, 1)], |_| {
        sends += 1;
        Submission::Accepted("r".into())
    });
    assert!(error.is_none());
    assert_eq!(steps, [admitted(2)]);
    assert_eq!(sends, 1);
    assert_eq!(p.cursor().unwrap(), 2);
}
/// Integrator item 2: the provider hears that an offset is finished only once the
/// cursor that says so is saved, so a crash between the two never opens a gap.
#[test]
fn provider_ack_follows_the_saved_cursor() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let path = d.path().join("bots/bots.sqlite3");
    let mut saved_when_acked = None;
    p.with_ack(
        Delivery {
            event: &event(),
            current: &event(),
            message: SEND,
            offset: 0,
            now: 1,
        },
        || Submission::Accepted("r".into()),
        |c| {
            if let Confirmation::Done(_) = c {
                let db = Connection::open(&path).unwrap();
                saved_when_acked = Some(
                    db.query_row("SELECT cursor FROM bot_streams", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap(),
                );
            }
        },
    )
    .unwrap();
    assert_eq!(saved_when_acked, Some(1));
    assert_eq!(p.cursor().unwrap(), 1);
}
/// Provider positions are offsets themselves: gaps are normal, everything up to the
/// last finished one is acknowledged, and an older one is finished and skipped.
#[test]
fn provider_positions_are_the_offsets() {
    let (_d, h) = setup();
    let mut p = Poll::take(&h, &event(), Order::Increasing, 0, 100).unwrap();
    assert_eq!(p.acknowledged().unwrap(), None);
    assert_eq!(route(&mut p, &event(), &event(), SEND, 100, 1), admitted(1));
    assert_eq!(p.acknowledged().unwrap(), Some(100));
    let later = Event {
        id: "two",
        body: "next",
        ..event()
    };
    assert_eq!(route(&mut p, &later, &event(), SEND, 105, 1), admitted(2));
    assert_eq!(p.acknowledged().unwrap(), Some(105));
    // WP7b D1: an older position is finished. The event admitted at 105 reads its
    // record there; one the stream never saw admits nothing. Neither moves the cursor.
    assert_eq!(
        route(&mut p, &later, &event(), SEND, 103, 1),
        Step::Done(Ack::Duplicate(2), Some(Reply::Delivered("r".into())))
    );
    let unseen = Event {
        id: "three",
        ..event()
    };
    assert_eq!(route(&mut p, &unseen, &event(), SEND, 104, 1), denied());
    assert_eq!(p.acknowledged().unwrap(), Some(105));
}
/// A replay after a crash in the middle of a turn, under a grant that changed while
/// the host was down, is the same delivery: it reads Unknown and the stream moves on.
#[test]
fn a_replay_under_a_new_grant_is_not_a_conflict() {
    let (d, h) = setup();
    let mut p = claim(&d, &h, &event(), 0).unwrap();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        p.with_ack(
            Delivery {
                event: &event(),
                current: &event(),
                message: SEND,
                offset: 0,
                now: 1,
            },
            || panic!("killed during the turn"),
            |_| (),
        )
    }));
    assert!(crashed.is_err());
    drop(p);
    drop(h);
    let h = open(d.path()).unwrap();
    // Admitting the send also moved the room's revision, to 2.
    h.membership("room", &Owner, "p", false, 2).unwrap();
    h.membership("room", &Owner, "p", true, 3).unwrap();
    let mut regranted = event();
    regranted.actor.grant_revision = 3;
    let mut p = claim(&d, &h, &event(), 100).unwrap();
    // The replay is the same event (the grant is not part of what was offered), so
    // it reads its record: no second turn, no send, and the stream moves on.
    let mut sends = 0;
    let got = p
        .deliver(
            Delivery {
                event: &regranted,
                current: &regranted,
                message: SEND,
                offset: 0,
                now: 101,
            },
            || {
                sends += 1;
                Submission::Accepted("again".into())
            },
        )
        .unwrap();
    assert_eq!(got, Step::Done(Ack::Duplicate(1), Some(Reply::Unknown)));
    assert_eq!(sends, 0);
    assert_eq!(p.cursor().unwrap(), 1);
    let owed = h.reply_records(&event()).unwrap();
    assert_eq!((owed[0].event.as_str(), &owed[0].reply), ("e", &Reply::Unknown));
}

#[test]
fn telegram_binding_is_checked_again_at_admission_after_its_author_leaves() {
    let (d, h) = setup();
    h.membership("room", &Owner, "q", true, 1).unwrap();
    let mut first = event();
    first.actor.origin = "telegram".into();
    first.thread = "-500/200";
    first.id = "-500:201";
    let mut poll = claim(&d, &h, &first, 0).unwrap();
    let mention = Message::Telegram {
        addressed: true,
        bound: false,
        age_secs: 1,
        bot: false,
    };
    assert_eq!(route(&mut poll, &first, &first, mention, 0, 1), admitted(1));
    let stale = Message::Telegram {
        addressed: false,
        bound: true,
        age_secs: 1,
        bot: false,
    };
    h.membership("room", &Owner, "p", false, 3).unwrap();
    first.actor.person = "q".into();
    first.id = "-500:202";
    assert_eq!(route(&mut poll, &first, &first, stale, 1, 2), denied());
    first.id = "-500:203";
    assert_eq!(route(&mut poll, &first, &first, mention, 2, 3), admitted(2));
}

#[test]
fn changed_person_at_joined_head_advances_without_disclosing_or_resending() {
    let (d,h)=setup();
    let mut p=claim(&d,&h,&event(),0).unwrap();
    let head=event();
    let second=Event{id:"second",body:"follow-up",..event()};
    let at=|e,offset|Delivery{event:e,current:e,message:SEND,offset,now:1};
    let stopped=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        p.deliver_all(&[at(&head,0),at(&second,1)], |_|panic!("interrupt after durable join"))
    }));
    assert!(stopped.is_err());
    assert_eq!(p.cursor().unwrap(),1);
    drop(p);
    drop(h);
    let h=open(d.path()).unwrap();
    let mut p=claim(&d,&h,&head,101).unwrap();
    let mut changed=Event{id:"second",body:"different",..event()};
    changed.actor.person="other".into();
    assert_eq!(route(&mut p,&changed,&changed,SEND,1,102),Step::Conflict);
    assert_eq!(p.cursor().unwrap(),1);
    changed.body="follow-up";
    assert_eq!(p.deliver(Delivery{event:&changed,current:&changed,message:SEND,offset:1,now:103},
        ||panic!("already admitted")).unwrap(),denied());
    assert_eq!(p.cursor().unwrap(),2);
}

#[test]
fn conflicting_or_stale_replay_stops_batch_before_new_work() {
    let (d,h)=setup();
    let mut p=claim(&d,&h,&event(),0).unwrap();
    assert_eq!(route(&mut p,&event(),&event(),SEND,0,1),admitted(1));
    let bad=Event{body:"changed",..event()};
    let stale=Event{account:"different",..event()};
    let next=Event{id:"later",..event()};
    for (event,expected) in [(&bad,Step::Conflict),(&stale,Step::Stale)] {
        let (steps,error)=p.deliver_all(&[
            Delivery{event,current:event,message:SEND,offset:0,now:2},
            Delivery{event:&next,current:&next,message:SEND,offset:1,now:2}
        ],|_|panic!("advanced beyond conflict"));
        assert!(error.is_none());
        assert_eq!(steps,[expected]);
        assert_eq!(p.cursor().unwrap(),1);
    }
}
