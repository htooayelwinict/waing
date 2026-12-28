#![cfg(any(target_os = "macos", target_os = "linux"))]
//! WP7b: one reply record. Each test was red first on 1a7f4410 against the old
//! API (the run is recorded in the WP7b report); these are their green forms.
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
fn poll<'a>(_: &tempfile::TempDir, h: &'a Host, now: i64) -> Poll<'a> {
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
fn hold(h: &Host, id: &str, body: &str) {
    let e = Event { id, ..event() };
    h.receive(&e, &e, 1, Gate::Ready).unwrap();
    h.submit(&e, &e, 2, || Submission::Held(body.into()))
        .unwrap();
}

#[test]
fn unreadable_membership_preserves_a_held_reply_and_aborts_new_admission() {
    let (d, h) = setup();
    hold(&h, "e", "saved answer");
    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    db.execute("UPDATE members SET epoch='invalid' WHERE actor='p'", []).unwrap();
    let next = Event { id:"next", ..event() };
    assert_eq!(h.receive(&next, &next, 3, Gate::Ready).unwrap_err().code, "storage_error");
    assert_eq!(h.retains_admission(&event(), &event()).unwrap_err().code, "storage_error");
    let (settled, fault) = h.drain_replies(&event(), 3, |_| panic!("grant unavailable"));
    assert!(settled.is_empty());
    assert_eq!(fault.unwrap().code, "storage_error");
    let rows = h.reply_records(&event()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reply, Reply::Held);
    assert_eq!(rows[0].text.as_deref(), Some("saved answer"));
    db.execute("UPDATE members SET epoch=1 WHERE actor='p'", []).unwrap();
    let (sent, fault) = h.drain_replies(&event(), 4, |_| Submission::Accepted("r".into()));
    assert!(fault.is_none());
    assert_eq!(sent, [(1, Reply::Delivered("r".into()))]);
    h.membership("room", &Owner, "p", false, 2).unwrap();
    assert_eq!(h.receive(&next, &next, 5, Gate::Ready).unwrap(), Ack::Denied);
}

/// No other writer may hold a write lock on `path` while a turn or a send runs.
fn writable(path: &std::path::Path) -> bool {
    let c = Connection::open(path).unwrap();
    c.busy_timeout(std::time::Duration::ZERO).unwrap();
    let ok = c.execute_batch("BEGIN IMMEDIATE").is_ok();
    let _ = c.execute_batch("ROLLBACK");
    ok
}

/// Item 7: a crash inside the turn leaves a reply that nothing sent. It must not
/// read as Unknown, which means "may have been sent".
#[test]
fn a_crash_inside_the_turn_reads_not_sent() {
    let (d, h) = setup();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll(&d, &h, 1).answer_all(
            &[at(&event(), SEND, 0, 1)],
            |_, _| panic!("killed in the turn"),
            |_, _| (),
        )
    }));
    assert!(crashed.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    let reply = h
        .submit(&event(), &event(), 3, || panic!("sent again"))
        .unwrap();
    assert_eq!(reply, Reply::NotSent, "nothing was sent, and the record knows it");
}
/// Item 8: a mention replayed after its acknowledgement was lost must not lift a
/// mute that the saved state still has.
#[test]
fn a_replayed_mention_lifts_no_mute() {
    let (d, h) = setup();
    let mention = Message::Slack {
        muted: true,
        mentioned: true,
        app: false,
        via: false,
        resume: false,
    };
    let muted = Message::Slack {
        muted: true,
        mentioned: false,
        app: false,
        via: false,
        resume: false,
    };
    let a = Event {
        id: "1",
        thread: "t",
        body: "@bot",
        ..event()
    };
    let b = Event {
        id: "2",
        thread: "t",
        body: "more",
        ..event()
    };
    let lost = at(&a, mention, 0, 1);
    poll(&d, &h, 1)
        .deliver(lost, || Submission::Accepted("r".into()))
        .unwrap();
    let batch = [at(&a, mention, 0, 200), at(&b, muted, 1, 200)];
    let (_, error) = poll(&d, &h, 200).deliver_all(&batch, |_| Submission::Accepted("r".into()));
    assert!(error.is_none());
    let posts: Vec<String> = h
        .pending("room", &Owner)
        .unwrap()
        .into_iter()
        .map(|(_, body)| body)
        .collect();
    assert_eq!(posts, ["@bot"]);
}
/// Item 9: a drain that fails part way still reports what it already settled.
#[test]
fn a_failing_drain_still_reports_what_it_sent() {
    let (d, h) = setup();
    hold(&h, "e", "first");
    hold(&h, "f", "second");
    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER full BEFORE UPDATE ON bot_replies
        WHEN NEW.state='sending' AND OLD.seq=2
        BEGIN SELECT RAISE(ABORT,'full'); END",
    )
    .unwrap();
    let (settled, error) = h.drain_replies(&event(), 3, |_| Submission::Accepted("r".into()));
    assert_eq!(settled, [(1, Reply::Delivered("r".into()))]);
    assert!(error.is_some());
}
/// Item 10: a denial is stored when it happens and reads the same afterwards,
/// also where nothing checks access again (a replay through the poll).
#[test]
fn a_denial_reads_the_same_on_every_later_look() {
    let (d, h) = setup();
    let e = event();
    let lost = at(&e, SEND, 0, 1);
    poll(&d, &h, 1)
        .deliver(lost, || Submission::Held("answer".into()))
        .unwrap();
    h.membership("room", &Owner, "p", false, 2).unwrap();
    let (settled, error) = h.drain_replies(&event(), 3, |_| panic!("sent to a revoked member"));
    assert!(error.is_none());
    assert_eq!(settled, [(1, Reply::Denied)]);
    let replay = poll(&d, &h, 200)
        .deliver(at(&event(), SEND, 0, 200), || panic!("sent again"))
        .unwrap();
    assert_eq!(replay, Step::Done(Ack::Duplicate(1), Some(Reply::Denied)));
}
/// Item 14: a held answer past its deadline is never sent late.
#[test]
fn a_held_reply_past_its_deadline_expires_unsent() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    let mut sent = 0;
    // The event's deadline is 20000; drain long after it.
    let (settled, error) = h.drain_replies(&event(), 30000, |_| {
        sent += 1;
        Submission::Accepted("r".into())
    });
    assert!(error.is_none());
    assert_eq!(sent, 0, "{settled:?}");
    assert_eq!(settled, [(1, Reply::Expired)]);
}
/// Item 14: no more than 1,000 replies wait on one stream.
#[test]
fn a_stream_holds_at_most_a_thousand_waiting_replies() {
    let (_d, h) = setup();
    let ids: Vec<String> = (0..=1000).map(|i| i.to_string()).collect();
    let mut last = None;
    for id in &ids {
        let e = Event { id, ..event() };
        last = Some(h.receive(&e, &e, 1, Gate::Ready).unwrap());
    }
    assert_eq!(last, Some(Ack::Unavailable));
}
/// The four-way disagreement: what a replay reports and what the owner's view
/// shows come from the same record.
#[test]
fn a_replay_and_the_owners_view_read_the_same_record() {
    let (d, h) = setup();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        poll(&d, &h, 0).with_ack(
            at(&event(), SEND, 0, 1),
            || panic!("killed during the turn"),
            |_| (),
        )
    }));
    assert!(crashed.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    h.membership("room", &Owner, "p", false, 2).unwrap();
    h.membership("room", &Owner, "p", true, 3).unwrap();
    let mut regranted = event();
    regranted.actor.grant_revision = 3;
    let got = poll(&d, &h, 200)
        .deliver(at(&regranted, SEND, 0, 201), || panic!("sent again"))
        .unwrap();
    let seen = h.reply_records(&event()).unwrap();
    let Step::Done(_, reply) = got else {
        panic!("{got:?}")
    };
    assert_eq!(reply.as_ref(), Some(&seen[0].reply));
    // The hand-off had started, so the one record says the send may have happened.
    assert_eq!(reply, Some(Reply::Unknown));
}
/// No turn or send runs while any database write lock is held.
#[test]
fn no_turn_or_send_runs_inside_a_write_transaction() {
    let (d, h) = setup();
    let path = d.path().join("bots/bots.sqlite3");
    let checked = std::cell::Cell::new(0);
    let (_, error) = poll(&d, &h, 1).answer_all(
        &[at(&event(), SEND, 0, 1)],
        |_, _| {
            assert!(writable(&path), "locked during the turn");
            checked.set(checked.get() + 1);
            Some("answer".into())
        },
        |_, _| {
            assert!(writable(&path), "locked during the acknowledgement");
            checked.set(checked.get() + 1);
        },
    );
    assert!(error.is_none());
    let second = Event {
        id: "f",
        ..event()
    };
    poll(&d, &h, 200)
        .deliver(at(&second, SEND, 1, 201), || {
            assert!(writable(&path), "locked during the hand-off");
            checked.set(checked.get() + 1);
            Submission::Held("later".into())
        })
        .unwrap();
    let (_, error) = h.drain_replies(&event(), 300, |_| {
        assert!(writable(&path), "locked during the send");
        checked.set(checked.get() + 1);
        Submission::Accepted("r".into())
    });
    assert!(error.is_none());
    // A turn, its two acknowledgements, a hand-off and two sends.
    assert_eq!(checked.get(), 6);
}
/// A provider that acknowledges on receipt hears nothing until the record and the
/// cursor are durable.
#[test]
fn an_acknowledgement_on_receipt_follows_the_durable_record_and_cursor() {
    let (d, h) = setup();
    let mut seen = vec![];
    poll(&d, &h, 1)
        .with_ack(
            at(&event(), SEND, 0, 1),
            || Submission::Accepted("r".into()),
            |c| {
                if let Confirmation::Received(_) = c {
                    let p = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
                    let cursor: i64 = p
                        .query_row("SELECT cursor FROM bot_streams", [], |r| r.get(0))
                        .unwrap();
                    let owed: String = p
                        .query_row("SELECT state FROM bot_replies", [], |r| r.get(0))
                        .unwrap();
                    seen.push((cursor, owed));
                }
            },
        )
        .unwrap();
    assert_eq!(seen, [(1, "owed".to_string())]);
}
/// A profile written by 1a7f4410 is refused with a typed fault, not read wrongly.
#[test]
fn a_profile_with_the_old_reply_tables_is_refused() {
    let (d, h) = setup();
    Connection::open(d.path().join("bots/bots.sqlite3"))
        .unwrap()
        .execute_batch("CREATE TABLE IF NOT EXISTS run_replies(run INTEGER PRIMARY KEY, receipt TEXT)")
        .unwrap();
    let got = h.receive(&event(), &event(), 1, Gate::Ready);
    assert_eq!(got.unwrap_err().code, "reply_store_outdated");
}

#[path = "support/fake_telegram.rs"]
mod fake_telegram;
/// W7-K5: a scheduled reply the provider throttles is held and sent on a later tick.
#[test]
fn a_throttled_scheduled_reply_is_held_and_sent_later() {
    use waing_bots_host::bridge::{Agent, Ask, Binding, Bridge, Scheduled};
    use waing_bots_transport::{Origin, telegram::Telegram};
    struct Echo;
    impl Agent for Echo {
        fn answer(&mut self, ask: &Ask) -> Option<String> {
            Some(format!("re: {}", ask.text))
        }
    }
    const T0: i64 = 1797552000000;
    const MINUTE: i64 = 60000;
    let (_d, h) = setup();
    let fake = fake_telegram::Fake::start();
    fake.with(|s| s.on_send.push_back(fake_telegram::OnSend::Throttle));
    let telegram = Telegram::new(fake_telegram::TOKEN, Origin::Loopback(fake.port)).unwrap();
    let binding = Binding {
        room: "room".into(),
        bot: "b".into(),
        host: "machine".into(),
        device: "d".into(),
        people: vec![("42".into(), "p".into())],
    };
    let brief = Scheduled {
        id: "brief".into(),
        schedule: "0 9 * * *".into(),
        zone: Some("Asia/Yangon".into()),
        grace: 60 * MINUTE,
        prompt: "morning brief".into(),
        thread: "42".into(),
    };
    let mut b = Bridge::new(h.clone(), telegram, binding, vec![brief], T0).unwrap();
    let due = T0 + 170 * MINUTE;
    b.tick(&mut Echo, due).unwrap();
    assert!(fake.posted().is_empty());
    b.tick(&mut Echo, due + 1000).unwrap();
    assert_eq!(fake.posted(), [(42, "re: morning brief".into())]);
}
/// Item 6: the text of a reply whose send may or may not have happened is shown to
/// the owner, until a verified receipt settles it.
#[test]
fn the_owner_sees_an_unknown_replys_text_until_a_receipt_settles_it() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    let (settled, _) = h.drain_replies(&event(), 3, |_| Submission::Unknown);
    assert_eq!(settled, [(1, Reply::Unknown)]);
    assert_eq!(
        h.reply_records(&event()).unwrap(),
        [Owed {
            event: "e".into(),
            reply: Reply::Unknown,
            text: Some("answer".into())
        }]
    );
    h.confirm_reply(&event(), "proof").unwrap();
    assert_eq!(
        h.reply_records(&event()).unwrap(),
        [Owed {
            event: "e".into(),
            reply: Reply::Delivered("proof".into()),
            text: None
        }]
    );
}
/// The old poll database is refused the same way.
#[test]
fn a_profile_with_the_old_poll_database_is_refused() {
    let (d, h) = setup();
    std::fs::write(d.path().join("bots/provider_poll.sqlite3"), b"").unwrap();
    let got = h.receive(&event(), &event(), 1, Gate::Ready);
    assert_eq!(got.unwrap_err().code, "reply_store_outdated");
}

const T0: i64 = 1797552000000;
const HOUR: i64 = 3600000;
/// A launched run of an hourly schedule that owes its reply.
fn owed_run(h: &Host) -> i64 {
    use waing_bots_host::schedules::{Admission, Rule};
    h.save_rule(
        &Rule {
            id: "brief",
            schedule: Some("0 * * * *"),
            zone: Some("UTC"),
            grace: HOUR,
            enabled: true,
        },
        T0 - 1,
    )
    .unwrap();
    let Admission::Launch(run) = h.run_due("brief", T0 + HOUR / 2).unwrap() else {
        panic!("not launched")
    };
    h.owe_scheduled(run, &event(), "thread", T0 + 2 * HOUR).unwrap();
    run
}
/// The same run with its answer held.
fn held_run(h: &Host) -> i64 {
    let run = owed_run(h);
    h.answer_scheduled(run, || Some("brief".into())).unwrap();
    run
}
/// Make every move of a reply record matching `when` fail, as a storage fault would.
fn break_storage(d: &tempfile::TempDir, h: &Host, when: &str) {
    // The record tables exist once any reply call has run.
    h.reply_records(&event()).unwrap();
    Connection::open(d.path().join("bots/bots.sqlite3"))
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER broken BEFORE UPDATE ON bot_replies WHEN {when}
             BEGIN SELECT RAISE(ABORT,'broken'); END"
        ))
        .unwrap();
}
/// Review R1-01: Stop arrives while a run's reply is with the route, and the send
/// never left this machine. A stopped run's reply ends there; it is not held again
/// and sent by a later drain.
#[test]
fn a_stop_during_a_send_that_never_left_ends_the_runs_reply() {
    let (_d, h) = setup();
    let run = held_run(&h);
    let now = T0 + HOUR / 2;
    let (settled, error) = h.drain_replies(&event(), now, |_| {
        h.cancel_history(run).unwrap();
        Submission::Held(String::new())
    });
    assert!(error.is_none());
    assert_eq!(settled, [(0, Reply::NotSent)]);
    let mut sends = 0;
    let (_, error) = h.drain_replies(&event(), now + 1, |_| {
        sends += 1;
        Submission::Accepted("r".into())
    });
    assert!(error.is_none());
    assert_eq!(sends, 0, "a stopped run's reply was sent");
    assert_eq!(h.scheduled_reply(run).unwrap(), Some(Reply::NotSent));
}
/// Review R1-03: a storage fault after admission, at the claim or when the answer
/// is saved, must not leave a record nothing can move. It ends NotSent, and the
/// next message in the thread is answered and sent.
#[test]
fn a_storage_fault_after_admission_ends_the_reply_and_frees_its_thread() {
    for broken in ["answering", "held"] {
        let (d, h) = setup();
        break_storage(&d, &h, &format!("NEW.state='{broken}' AND OLD.seq=1"));
        let (_, error) = poll(&d, &h, 1).answer_all(
            &[at(&event(), SEND, 0, 1)],
            |_, _| Some("lost".into()),
            |_, _| (),
        );
        assert!(error.is_some(), "{broken}");
        assert_eq!(
            h.reply_records(&event()).unwrap()[0].reply,
            Reply::NotSent,
            "{broken}"
        );
        let next = Event {
            id: "f",
            ..event()
        };
        let (_, error) = poll(&d, &h, 200).answer_all(
            &[at(&next, SEND, 1, 201)],
            |_, _| Some("answer".into()),
            |_, _| (),
        );
        assert!(error.is_none(), "{broken}");
        let (settled, error) = h.drain_replies(&event(), 300, |_| Submission::Accepted("r".into()));
        assert!(error.is_none(), "{broken}");
        assert_eq!(settled, [(2, Reply::Delivered("r".into()))], "{broken}");
    }
}
/// Review R1-03 on the hand-off path: a fault at its claim ends the record before
/// anything is handed off.
#[test]
fn a_storage_fault_at_the_hand_off_claim_hands_nothing_off() {
    let (d, h) = setup();
    break_storage(&d, &h, "NEW.state='sending' AND OLD.state='owed'");
    let got = poll(&d, &h, 1).deliver(at(&event(), SEND, 0, 1), || panic!("handed off"));
    assert!(got.is_err());
    assert_eq!(h.reply_records(&event()).unwrap()[0].reply, Reply::NotSent);
}
/// Review R2-03: the same for a schedule's reply, at its claim and when its answer
/// is saved. The reply reads NotSent and its run ends with the fault.
#[test]
fn a_storage_fault_ends_a_schedules_reply_and_its_run() {
    for broken in ["answering", "held"] {
        let (d, h) = setup();
        let run = owed_run(&h);
        break_storage(&d, &h, &format!("NEW.state='{broken}' AND OLD.run IS NOT NULL"));
        let got = h.answer_scheduled(run, || Some("brief".into()));
        assert!(got.is_err(), "{broken}");
        assert_eq!(h.scheduled_reply(run).unwrap(), Some(Reply::NotSent), "{broken}");
        assert_eq!(
            h.dispatch_result(run).unwrap(),
            ("dispatch_failed".into(), Some("storageFault".into())),
            "{broken}"
        );
    }
}
/// Review R1-08: a deadline is settled also while nothing may be sent. A held reply
/// past its deadline reads Expired with sharing off, and its run ends.
#[test]
fn a_deadline_is_settled_while_sharing_is_off() {
    let (_d, h) = setup();
    hold(&h, "e", "answer");
    let run = held_run(&h);
    h.sharing(&Owner, true, false).unwrap();
    let (settled, error) = h.drain_replies(&event(), T0 + 3 * HOUR, |_| panic!("sent"));
    assert!(error.is_none());
    assert_eq!(settled, [(1, Reply::Expired), (0, Reply::Expired)]);
    assert_eq!(
        h.dispatch_result(run).unwrap(),
        ("dispatch_failed".into(), Some("replyExpired".into()))
    );
}
/// Review R1-02: a delivery below the cursor is finished, whatever became of it. An
/// event admitted at another offset reads its record; one that admitted nothing
/// stays refused. Both are confirmed again, so a provider that acknowledges on
/// receipt and lost the first acknowledgement stops offering them.
#[test]
fn a_delivery_below_the_cursor_is_finished_and_confirmed_again() {
    let (d, h) = setup();
    let muted = Message::Slack {
        muted: true,
        mentioned: false,
        app: false,
        via: false,
        resume: false,
    };
    let refused = Event {
        id: "r",
        ..event()
    };
    let mut p = poll(&d, &h, 1);
    let first = p.deliver(at(&refused, muted, 0, 1), || panic!("sent")).unwrap();
    assert_eq!(first, Step::Done(Ack::Denied, None));
    p.deliver(at(&event(), SEND, 1, 1), || Submission::Accepted("r".into()))
        .unwrap();
    let mut confirmed = 0;
    let again = p
        .with_ack(at(&refused, muted, 0, 2), || panic!("sent"), |_| confirmed += 1)
        .unwrap();
    assert_eq!(again, Step::Done(Ack::Denied, None));
    assert_eq!(confirmed, 1);
    // The same event offered again at an offset the stream never recorded.
    let mut received = 0;
    let moved = p
        .with_ack(at(&event(), SEND, 0, 2), || panic!("sent again"), |c| {
            if let Confirmation::Received(_) = c {
                received += 1;
            }
        })
        .unwrap();
    assert_eq!(
        moved,
        Step::Done(Ack::Duplicate(1), Some(Reply::Delivered("r".into())))
    );
    assert_eq!(received, 1);
    assert_eq!(p.cursor().unwrap(), 2);
}

#[test]
fn manual_run_cannot_be_routed_as_an_automatic_reply() {
    use waing_bots_host::schedules::Admission;
    let (_dir, h) = setup();
    let scheduled = owed_run(&h);
    assert!(
        h.owe_scheduled(scheduled + 1, &event(), "thread", T0 + HOUR)
            .is_err()
    );
    let Admission::Launch(manual) = h.run_now("brief", "explicit", T0 + HOUR).unwrap() else {
        panic!("missing run")
    };
    assert!(
        h.owe_scheduled(manual, &event(), "thread", T0 + HOUR)
            .is_err()
    );
    assert_eq!(h.scheduled_reply(manual).unwrap(), None);
    assert_eq!(h.scheduled_reply(scheduled).unwrap(), Some(Reply::Pending));
}

#[test]
fn admission_lookup_is_read_only_before_the_first_delivery() {
    let (d, h) = setup();
    let db = Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    assert!(!h.retains_admission(&event(), &event()).unwrap());
    let tables: i64 = db
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name IN ('bot_replies','bot_inbox')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    db.execute_batch("CREATE TABLE bot_inbox(event TEXT)")
        .unwrap();
    assert!(h.retains_admission(&event(), &event()).is_err());
    db.execute_batch("CREATE TABLE run_replies(run INTEGER PRIMARY KEY)")
        .unwrap();
    assert_eq!(
        h.retains_admission(&event(), &event()).unwrap_err().code,
        "reply_store_outdated"
    );
}
