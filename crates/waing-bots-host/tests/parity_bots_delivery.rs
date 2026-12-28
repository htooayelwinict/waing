#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Connector delivery parity with Orca 3036a454. Synthetic identities, fake clock, no transport.
use waing_bots_host::provider_routing::*;
use waing_bots_host::{Host, ingress::*, open, outbox::*, turns::Audience::Owner};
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
        id: "e",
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
const MUTED: Message = Message::Slack {
    muted: true,
    mentioned: false,
    app: false,
    via: false,
    resume: false,
};
fn poll<'a>(_: &tempfile::TempDir, h: &'a Host, now: i64) -> Poll<'a> {
    Poll::claim(h, &event(), Order::Contiguous, now, now + 10)
        .unwrap()
        .unwrap()
}
fn at<'a>(event: &'a Event<'a>, message: Message<'a>, offset: i64, now: i64) -> Delivery<'a> {
    Delivery {
        event,
        current: event,
        message,
        offset,
        now,
    }
}
fn delivered(r: &str) -> Option<Reply> {
    Some(Reply::Delivered(r.into()))
}

/// Deliver once, lose the completion ACK, reopen, apply `change`, then redeliver.
fn redeliver(message: Message, now: i64, change: impl FnOnce(&Host)) -> Step {
    let (d, h) = setup();
    let e = event();
    let lost = at(&e, SEND, 0, 1);
    poll(&d, &h, 1)
        .deliver(lost, || Submission::Accepted("r".into()))
        .unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    change(&h);
    let mut p = poll(&d, &h, now);
    let step = p
        .deliver(at(&e, message, 0, now), || panic!("sent twice"))
        .unwrap();
    assert_eq!(p.cursor().unwrap(), 1);
    step
}
#[test]
fn lost_ack_after_deadline_keeps_the_delivered_result() {
    assert_eq!(
        redeliver(SEND, 19000, |_| ()),
        Step::Done(Ack::Duplicate(1), delivered("r"))
    );
}
#[test]
fn lost_ack_after_mute_keeps_the_delivered_result() {
    assert_eq!(
        redeliver(MUTED, 100, |_| ()),
        Step::Done(Ack::Duplicate(1), delivered("r"))
    );
}
#[test]
fn lost_ack_after_revocation_keeps_the_delivered_result() {
    assert_eq!(
        redeliver(SEND, 100, |h| h
            .membership("room", &Owner, "p", false, 2)
            .unwrap()),
        Step::Done(Ack::Duplicate(1), delivered("r"))
    );
}
#[test]
fn interrupted_pickup_past_deadline_is_unknown_and_never_sent() {
    let (d, h) = setup();
    let e = event();
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll(&d, &h, 1)
            .with_ack(
                at(&e, SEND, 0, 1),
                || panic!("sent before pickup"),
                |_| panic!("synthetic shutdown"),
            )
            .map(drop)
            .unwrap();
    }));
    assert!(cut.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    let step = poll(&d, &h, 19000)
        .deliver(at(&e, SEND, 0, 19000), || panic!("sent on replay"))
        .unwrap();
    // WP7b D2 (differs from Orca on purpose): the record shows nothing was handed
    // off, so the reply reads NotSent, and a later "receipt" for it is refused.
    assert_eq!(step, Step::Done(Ack::Duplicate(1), Some(Reply::NotSent)));
    assert_eq!(h.confirm_reply(&e, "proof").unwrap(), Reply::Denied);
}
#[test]
fn altered_replay_never_reads_the_recorded_result() {
    let (d, h) = setup();
    let e = event();
    let mut p = poll(&d, &h, 1);
    p.deliver(at(&e, SEND, 0, 1), || Submission::Accepted("r".into()))
        .unwrap();
    let altered = Event {
        body: "changed",
        ..event()
    };
    assert_eq!(
        p.deliver(at(&altered, SEND, 1, 2), || panic!("altered sent"))
            .unwrap(),
        Step::Done(Ack::Denied, None)
    );
}
#[test]
fn swapped_installation_never_reads_the_old_result() {
    let (d, h) = setup();
    let e = event();
    let lost = at(&e, SEND, 0, 1);
    let mut p = poll(&d, &h, 1);
    p.deliver(lost, || Submission::Accepted("r".into()))
        .unwrap();
    let swapped = Event {
        device: "other",
        ..event()
    };
    let mut replay = at(&e, SEND, 0, 2);
    replay.current = &swapped;
    assert_eq!(
        p.deliver(replay, || panic!("sent to the new device"))
            .unwrap(),
        Step::Done(Ack::Denied, None)
    );
}

fn hold(h: &Host, id: &str, body: &str) {
    let e = Event { id, ..event() };
    h.receive(&e, &e, 1, Gate::Ready).unwrap();
    assert_eq!(
        h.submit(&e, &e, 2, || Submission::Held(body.into()))
            .unwrap(),
        Reply::Held
    );
}
/// Drain with `send`, returning the bodies handed off and the settled results.
fn drain(
    h: &Host,
    current: &Event,
    mut send: impl FnMut(&str) -> Submission,
) -> (Vec<String>, Vec<(i64, Reply)>) {
    let mut sent = vec![];
    let (settled, error) = h.drain_replies(current, 2, |r| {
        sent.push(r.body.clone());
        send(&r.body)
    });
    assert!(error.is_none(), "{error:?}");
    (sent, settled)
}
fn accept(_: &str) -> Submission {
    Submission::Accepted("r".into())
}
#[test]
fn held_reply_survives_restart_and_is_sent_once() {
    let (d, h) = setup();
    hold(&h, "e", "answer");
    drop(h);
    let h = open(d.path()).unwrap();
    let mut seen = None;
    let (settled, _) = h.drain_replies(&event(), 2, |r| {
        seen = Some(r.clone());
        accept("")
    });
    assert_eq!(settled, [(1, Reply::Delivered("r".into()))]);
    assert_eq!(
        seen,
        Some(HeldReply {
            seq: 1,
            room: "room".into(),
            thread: "thread".into(),
            person: "p".into(),
            body: "answer".into(),
        })
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(drain(&h, &event(), accept), (vec![], vec![]));
    assert_eq!(
        h.submit(&event(), &event(), 3, || panic!("sent again"))
            .unwrap(),
        Reply::Delivered("r".into())
    );
}
#[test]
fn unreachable_held_reply_keeps_its_threads_later_ones_behind_it() {
    let (_d, h) = setup();
    for (id, body) in [("z", "first"), ("m", "second"), ("a", "third")] {
        hold(&h, id, body);
    }
    let other = say("o", "elsewhere", "hello");
    h.receive(&other, &other, 1, Gate::Ready).unwrap();
    h.submit(&other, &other, 2, || Submission::Held("other".into()))
        .unwrap();
    let (sent, settled) = drain(&h, &event(), |body| match body {
        "second" => Submission::Held(String::new()),
        _ => accept(body),
    });
    assert_eq!(sent, ["first", "second", "other"]);
    assert_eq!(
        settled,
        [
            (1, Reply::Delivered("r".into())),
            (2, Reply::Held),
            (4, Reply::Delivered("r".into()))
        ]
    );
    assert_eq!(drain(&h, &event(), accept).0, ["second", "third"]);
}
#[test]
fn drained_reply_with_a_lost_result_is_never_resent() {
    let (d, h) = setup();
    hold(&h, "e", "answer");
    assert_eq!(
        drain(&h, &event(), |_| Submission::Unknown).1,
        [(1, Reply::Unknown)]
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(drain(&h, &event(), accept), (vec![], vec![]));
    assert_eq!(
        h.confirm_reply(&event(), "proof").unwrap(),
        Reply::Delivered("proof".into())
    );
}
#[test]
fn host_death_during_a_drain_is_unknown_and_never_resent() {
    let (d, h) = setup();
    hold(&h, "e", "answer");
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drain(&h, &event(), |_| panic!("synthetic shutdown"))
    }));
    assert!(cut.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(drain(&h, &event(), accept), (vec![], vec![]));
    assert_eq!(
        h.submit(&event(), &event(), 3, || panic!("sent again"))
            .unwrap(),
        Reply::Unknown
    );
}
fn kept_texts(d: &tempfile::TempDir) -> Vec<String> {
    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    let mut q = db
        .prepare("SELECT text FROM bot_replies WHERE text IS NOT NULL ORDER BY id")
        .unwrap();
    let rows = q.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}
#[test]
fn unsent_reply_keeps_its_text_when_requeueing_fails() {
    let (d, h) = setup();
    hold(&h, "e", "answer");
    hold(&h, "f", "later");
    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER full BEFORE UPDATE ON bot_replies
        WHEN OLD.state='sending' AND NEW.state='held'
        BEGIN SELECT RAISE(ABORT,'full'); END",
    )
    .unwrap();
    // The route says nothing left this machine, and saving that fails.
    let (_, failed) = h.drain_replies(&event(), 2, |r| Submission::Held(r.body.clone()));
    assert!(failed.is_some());
    db.execute_batch("DROP TRIGGER full").unwrap();
    drop((db, h));
    let h = open(d.path()).unwrap();
    assert_eq!(kept_texts(&d), ["answer", "later"]);
    // Nothing durable says it was not sent, so it is never offered again.
    let (sent, settled) = drain(&h, &event(), accept);
    assert_eq!(
        (sent, settled),
        (
            vec!["later".into()],
            vec![(2, Reply::Delivered("r".into()))]
        )
    );
    assert_eq!(
        h.submit(&event(), &event(), 3, || panic!("sent again"))
            .unwrap(),
        Reply::Unknown
    );
    assert_eq!(kept_texts(&d), ["answer"]);
    // A verified receipt settles it, and the text goes.
    h.confirm_reply(&event(), "proof").unwrap();
    assert!(kept_texts(&d).is_empty());
}
#[test]
fn revoked_member_gets_no_held_reply() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    h.membership("room", &Owner, "p", false, 2).unwrap();
    assert_eq!(
        drain(&h, &event(), accept),
        (vec![], vec![(1, Reply::Denied)])
    );
    h.membership("room", &Owner, "p", true, 3).unwrap();
    assert_eq!(drain(&h, &event(), accept), (vec![], vec![]));
}
#[test]
fn signed_out_host_keeps_held_replies() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    h.sharing(&Owner, false, true).unwrap();
    assert_eq!(drain(&h, &event(), accept), (vec![], vec![]));
    h.sharing(&Owner, true, true).unwrap();
    assert_eq!(drain(&h, &event(), accept).0, ["answer"]);
}
#[test]
fn held_reply_never_crosses_accounts_or_devices() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    for other in [
        Event {
            account: "other",
            ..event()
        },
        Event {
            installation: "other",
            ..event()
        },
        Event {
            device: "other",
            ..event()
        },
    ] {
        assert_eq!(drain(&h, &other, accept), (vec![], vec![]));
    }
    assert_eq!(drain(&h, &event(), accept).0, ["answer"]);
}
#[test]
fn replayed_pickup_leaves_a_held_reply_waiting() {
    let (d, h) = setup();
    let e = event();
    let lost = at(&e, SEND, 0, 1);
    let step = poll(&d, &h, 1)
        .deliver(lost, || Submission::Held("answer".into()))
        .unwrap();
    assert_eq!(step, Step::Done(Ack::Received(1), Some(Reply::Held)));
    drop(h);
    let h = open(d.path()).unwrap();
    let step = poll(&d, &h, 100)
        .deliver(at(&e, SEND, 0, 100), || panic!("sent on replay"))
        .unwrap();
    assert_eq!(step, Step::Done(Ack::Duplicate(1), Some(Reply::Held)));
    assert_eq!(drain(&h, &event(), accept).0, ["answer"]);
}
#[test]
fn concurrent_drains_hand_off_once() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    let gate = std::sync::Barrier::new(2);
    let run = || {
        gate.wait();
        drain(&h, &event(), accept).0.len()
    };
    let total = std::thread::scope(|s| {
        let other = s.spawn(run);
        run() + other.join().unwrap()
    });
    assert_eq!(total, 1);
}

fn say<'a>(id: &'a str, thread: &'a str, body: &'a str) -> Event<'a> {
    Event {
        id,
        thread,
        body,
        ..event()
    }
}
/// Deliver one poll's answer in order. Returns the steps and the events answered.
fn deliver_all(p: &mut Poll, rows: &[(&Event, Message)], now: i64) -> (Vec<Step>, Vec<String>) {
    let batch: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, (e, m))| at(e, *m, i as i64, now))
        .collect();
    let mut answered = vec![];
    let (steps, error) = p.deliver_all(&batch, |e| {
        answered.push(e.id.to_owned());
        accept("")
    });
    assert!(error.is_none());
    (steps, answered)
}
fn posts(h: &Host) -> Vec<String> {
    h.pending("room", &Owner)
        .unwrap()
        .into_iter()
        .map(|(_, body)| body)
        .collect()
}
#[test]
fn sends_that_waited_together_share_one_turn_and_answer() {
    let (d, h) = setup();
    let (a, b, c) = (
        say("1", "t", "one"),
        say("2", "t", "two"),
        say("3", "t", "three"),
    );
    let mut p = poll(&d, &h, 1);
    let (steps, answered) = deliver_all(&mut p, &[(&a, SEND), (&b, SEND), (&c, SEND)], 1);
    assert_eq!(posts(&h), ["one\n\ntwo\n\nthree"]);
    assert_eq!(answered, ["1"]);
    assert_eq!(
        steps,
        [
            Step::Done(Ack::Received(1), delivered("r")),
            Step::Done(Ack::Duplicate(1), delivered("r")),
            Step::Done(Ack::Duplicate(1), delivered("r")),
        ]
    );
    assert_eq!(p.cursor().unwrap(), 3);
}
#[test]
fn another_thread_between_sends_keeps_its_own_turn() {
    let (d, h) = setup();
    let (a, b, c) = (
        say("1", "t", "one"),
        say("2", "other", "aside"),
        say("3", "t", "two"),
    );
    let (_, answered) = deliver_all(
        &mut poll(&d, &h, 1),
        &[(&a, SEND), (&b, SEND), (&c, SEND)],
        1,
    );
    assert_eq!(posts(&h), ["one\n\ntwo", "aside"]);
    assert_eq!(answered, ["1", "2"]);
}
#[test]
fn another_person_ends_the_shared_turn() {
    let (d, h) = setup();
    h.membership("room", &Owner, "q", true, 1).unwrap();
    let (a, mut b, c) = (
        say("1", "t", "one"),
        say("2", "t", "mine"),
        say("3", "t", "two"),
    );
    b.actor.person = "q".into();
    let (_, answered) = deliver_all(
        &mut poll(&d, &h, 1),
        &[(&a, SEND), (&b, SEND), (&c, SEND)],
        1,
    );
    assert_eq!(posts(&h), ["one", "mine", "two"]);
    assert_eq!(answered, ["1", "2", "3"]);
}
#[test]
fn resume_runs_alone() {
    let resume = Message::Slack {
        muted: false,
        mentioned: false,
        app: false,
        via: false,
        resume: true,
    };
    let (d, h) = setup();
    let (a, b, c) = (
        say("1", "t", "one"),
        say("2", "t", "go on"),
        say("3", "t", "two"),
    );
    deliver_all(
        &mut poll(&d, &h, 1),
        &[(&a, SEND), (&b, resume), (&c, SEND)],
        1,
    );
    assert_eq!(posts(&h), ["one", "go on", "two"]);
}
#[test]
fn send_too_close_to_its_deadline_is_refused_alone() {
    let (d, h) = setup();
    let (a, mut b, c) = (
        say("1", "t", "one"),
        say("2", "t", "late"),
        say("3", "t", "two"),
    );
    b.expires = 10000;
    let (steps, _) = deliver_all(
        &mut poll(&d, &h, 1),
        &[(&a, SEND), (&b, SEND), (&c, SEND)],
        1,
    );
    assert_eq!(posts(&h), ["one\n\ntwo"]);
    assert_eq!(steps[1], Step::Done(Ack::Expired, None));
}
#[test]
fn mention_that_unmutes_carries_the_sends_behind_it() {
    let mention = Message::Slack {
        muted: true,
        mentioned: true,
        app: false,
        via: false,
        resume: false,
    };
    let bot = Message::Slack {
        muted: true,
        mentioned: false,
        app: true,
        via: false,
        resume: false,
    };
    let (d, h) = setup();
    let (a, b, c) = (
        say("1", "t", "@bot"),
        say("2", "t", "more"),
        say("3", "t", "echo"),
    );
    let (steps, _) = deliver_all(
        &mut poll(&d, &h, 1),
        &[(&a, mention), (&b, MUTED), (&c, bot)],
        1,
    );
    // Once the thread is unmuted, other apps reach it again too.
    assert_eq!(posts(&h), ["@bot\n\nmore\n\necho"]);
    assert_eq!(steps[2], Step::Done(Ack::Duplicate(1), delivered("r")));
}
const MENTION: Message = Message::Slack {
    muted: true,
    mentioned: true,
    app: false,
    via: false,
    resume: false,
};
fn second_person(h: &Host) -> Actor {
    h.membership("room", &Owner, "q", true, 1).unwrap();
    Actor {
        person: "q".into(),
        ..event().actor
    }
}
#[test]
fn mention_unmutes_the_thread_for_everyone_behind_it() {
    let (d, h) = setup();
    let q = Event {
        actor: second_person(&h),
        ..say("2", "t", "also staging")
    };
    let (a, c) = (say("1", "t", "@bot look"), say("3", "t", "and the logs"));
    let elsewhere = say("4", "still muted", "hm");
    let (steps, _) = deliver_all(
        &mut poll(&d, &h, 1),
        &[(&a, MENTION), (&q, MUTED), (&c, MUTED), (&elsewhere, MUTED)],
        1,
    );
    assert_eq!(posts(&h), ["@bot look", "also staging", "and the logs"]);
    assert_eq!(steps[3], Step::Done(Ack::Denied, None));
}
#[test]
fn replayed_mention_still_unmutes_the_sends_behind_it() {
    let (d, h) = setup();
    let (a, b) = (say("1", "t", "@bot"), say("2", "t", "more"));
    let lost = at(&a, MENTION, 0, 1);
    poll(&d, &h, 1).deliver(lost, || accept("")).unwrap();
    deliver_all(&mut poll(&d, &h, 100), &[(&a, MENTION), (&b, MUTED)], 100);
    // WP7b D3 (differs from Orca on purpose, item 8): the replayed mention is below
    // the cursor and is not processed again, so it lifts no mute; the saved mute
    // state that came with `b` decides.
    assert_eq!(posts(&h), ["@bot"]);
}
#[test]
fn refused_mention_unmutes_nothing() {
    let (d, h) = setup();
    let stranger = Event {
        actor: Actor {
            person: "stranger".into(),
            ..event().actor
        },
        ..say("1", "t", "@bot")
    };
    let b = say("2", "t", "more");
    let (steps, _) = deliver_all(
        &mut poll(&d, &h, 1),
        &[(&stranger, MENTION), (&b, MUTED)],
        1,
    );
    assert_eq!(steps, [(); 2].map(|_| Step::Done(Ack::Denied, None)));
}
#[test]
fn failure_inside_a_batch_keeps_the_finished_results() {
    let (d, h) = setup();
    let (a, b) = (say("1", "t", "one"), say("2", "u", "two"));
    let batch = [at(&a, SEND, 0, 1), at(&b, SEND, 1, 1)];
    let (steps, error) = poll(&d, &h, 1).deliver_all(&batch, |_| {
        let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON posts BEGIN SELECT RAISE(ABORT,'full'); END",
        )
        .unwrap();
        accept("")
    });
    assert_eq!(steps, [Step::Done(Ack::Received(1), delivered("r"))]);
    assert!(error.is_some());
}
#[test]
fn lost_ack_reads_the_result_under_the_current_grant() {
    let (d, h) = setup();
    let e = event();
    let lost = at(&e, SEND, 0, 1);
    poll(&d, &h, 1).deliver(lost, || accept("")).unwrap();
    let now = Event {
        actor: Actor {
            grant_revision: 2,
            policy_revision: 2,
            role: "viewer".into(),
            ..event().actor
        },
        ..event()
    };
    let replay = Delivery {
        current: &now,
        ..at(&e, SEND, 0, 100)
    };
    assert_eq!(
        poll(&d, &h, 100)
            .deliver(replay, || panic!("sent twice"))
            .unwrap(),
        Step::Done(Ack::Duplicate(1), delivered("r"))
    );
}
#[test]
fn carried_send_replays_the_shared_result_after_restart() {
    let (d, h) = setup();
    let (a, b) = (say("1", "t", "one"), say("2", "t", "two"));
    let batch = [at(&a, SEND, 0, 1), at(&b, SEND, 1, 1)];
    let (steps, _) = poll(&d, &h, 1).deliver_all(&batch, |_| Submission::Unknown);
    // WP7b D1 (differs from Orca on purpose): the cursor moves when the record is
    // saved, not when the provider took the acknowledgement, so both report now.
    assert_eq!(
        steps,
        [
            Step::Done(Ack::Received(1), Some(Reply::Unknown)),
            Step::Done(Ack::Duplicate(1), Some(Reply::Unknown))
        ]
    );
    drop(h);
    let h = open(d.path()).unwrap();
    h.confirm_reply(&a, "proof").unwrap();
    let mut p = poll(&d, &h, 19000);
    let (steps, answered) = deliver_all(&mut p, &[(&a, SEND), (&b, SEND)], 19000);
    // Both are below the saved cursor: finished, skipped, and answered by no one.
    assert!(steps.is_empty());
    assert!(answered.is_empty());
    assert_eq!(posts(&h).len(), 1);
    assert_eq!(
        h.submit(&b, &b, 5, || panic!("second answer")).unwrap(),
        Reply::Delivered("proof".into())
    );
}
#[test]
fn shared_turn_never_reaches_past_a_missing_offset() {
    let (d, h) = setup();
    let (a, c) = (say("1", "t", "one"), say("3", "t", "three"));
    let batch = [at(&a, SEND, 0, 1), at(&c, SEND, 2, 1)];
    let (steps, _) = poll(&d, &h, 1).deliver_all(&batch, |_| accept(""));
    assert_eq!(steps[1], Step::Deferred);
    assert_eq!(posts(&h), ["one"]);
}
/// The documented use: every answer is handed in as held, then drained.
#[test]
fn new_answer_waits_behind_a_held_one() {
    let (_d, h) = setup();
    hold(&h, "a", "first");
    let blocked = |_: &str| Submission::Held(String::new());
    assert_eq!(drain(&h, &event(), blocked).0, ["first"]);
    hold(&h, "b", "second");
    assert_eq!(drain(&h, &event(), accept).0, ["first", "second"]);
}


// W7B-K4/K5 planned cases: private provider admission and delivery-confirmation
// hooks are not public fixture APIs. Existing lost-ack, revoked-member, held,
// and unknown-send cases above cover their host-visible preservation rules.
#[test]
fn w7b_k4_k5_unknown_held_delivery_stays_pending_without_a_second_send() {
    let (d, h) = setup();
    let original = Event { id: "w7b", ..event() };
    hold(&h, original.id, "answer");
    assert_eq!(drain(&h, &event(), |_| Submission::Unknown).1, [(1, Reply::Unknown)]);
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(drain(&h, &event(), accept), (vec![], vec![]));
    assert_eq!(h.confirm_reply(&event(), "receipt").unwrap(), Reply::Denied);
    assert_eq!(
        h.confirm_reply(&original, "receipt").unwrap(),
        Reply::Delivered("receipt".into())
    );
    assert_eq!(drain(&h, &original, accept), (vec![], vec![]));
}
