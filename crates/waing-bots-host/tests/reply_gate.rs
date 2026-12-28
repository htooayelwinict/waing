#![cfg(any(target_os = "macos", target_os = "linux"))]
//! WP-C2's register entry C2-00c: the reply path honours the effective switch (the
//! owner's choice, Skip and the team block). A bot that may not start work starts
//! no turn and sends nothing, from the Telegram bridge or from a schedule, and an
//! event that arrives meanwhile is not admitted. Stop and receipt recovery still work.
#[path = "support/fake_telegram.rs"]
mod fake_telegram;
use waing_bots_host::bridge::{Agent, Ask, Binding, Bridge, Scheduled, StepError};
use waing_bots_host::outbox::{Reply, Submission};
use waing_bots_host::schedules::{Admission, Rule};
use waing_bots_host::{Host, ingress::*, open, turns::Audience::Owner};
use waing_bots_transport::{Origin, telegram::Telegram};
use waing_bots_wire::Actor;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NOW: i64 = 1797552000000;
const HOUR: i64 = 3600000;
const MINUTE: i64 = 60000;

fn setup() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    (d, h)
}
/// A management command from the owner's terminal, as the app sends it.
fn manage(h: &Host, action: &str, target: &str, revision: u64, mut fields: serde_json::Value) {
    fields["major"] = 1.into();
    fields["operation_id"] = format!("{action}{revision}").into();
    fields["expected_revision"] = revision.into();
    fields["target"] = target.into();
    fields["action"] = action.into();
    let body = serde_json::to_vec(&fields).unwrap();
    let request =
        waing_bots_wire::decode(&[&(body.len() as u32).to_be_bytes()[..], &body].concat()).unwrap();
    let actor = Actor {
        bot: target.into(),
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        tenant: "local".into(),
        role: "owner".into(),
        grant_revision: 1,
        policy_revision: 1,
    };
    h.apply(waing_bots_wire::Command { actor, request }).unwrap();
}
/// The owner's switch, as the app sets it (settings.update at the given revision).
fn switch(h: &Host, revision: u64, on: bool) {
    manage(h, "settings.update", "local", revision, serde_json::json!({"enabled":on}));
}
#[derive(Clone, Copy, Debug)]
enum Close {
    Switch,
    Team,
}
fn close(h: &Host, how: Close) {
    match how {
        Close::Switch => switch(h, 0, false),
        Close::Team => h.set_team_blocked(true).unwrap(),
    }
}
fn reopen(h: &Host, how: Close) {
    match how {
        Close::Switch => switch(h, 1, true),
        Close::Team => h.set_team_blocked(false).unwrap(),
    }
}
fn event(id: &'static str) -> Event<'static> {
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
        id,
        body: "hello",
        expires: NOW + HOUR,
    }
}
fn rule(h: &Host, id: &str) {
    h.save_rule(
        &Rule {
            id,
            schedule: Some("0 * * * *"),
            zone: Some("UTC"),
            grace: HOUR,
            enabled: true,
        },
        NOW - 1,
    )
    .unwrap();
}
fn launch(h: &Host, id: &str) -> i64 {
    let Admission::Launch(run) = h.run_due(id, NOW + HOUR / 2).unwrap() else {
        panic!("{id} not launched")
    };
    h.owe_scheduled(run, &event("e"), id, NOW + HOUR).unwrap();
    run
}

/// Work admitted before the switch went off is neither answered nor sent while it is
/// off; a new event is refused, not queued as owed. Receipts still settle, Stop still
/// ends a run and its reply, and held replies go out once the switch is back on.
#[test]
fn a_closed_bot_starts_no_turn_and_sends_nothing() {
    for how in [Close::Switch, Close::Team] {
        let (_d, h) = setup();
        let now = NOW + HOUR / 2;
        // Open: one reply goes out with an unknown outcome, one is held, one is owed.
        h.receive(&event("u"), &event("u"), now, Gate::Ready).unwrap();
        h.submit(&event("u"), &event("u"), now, || Submission::Unknown)
            .unwrap();
        let e = Event {
            thread: "other",
            ..event("h")
        };
        h.receive(&e, &e, now, Gate::Ready).unwrap();
        h.submit(&e, &e, now, || Submission::Held("held".into()))
            .unwrap();
        h.receive(&event("o"), &event("o"), now, Gate::Ready).unwrap();
        rule(&h, "brief");
        rule(&h, "late");
        let brief = launch(&h, "brief");
        let late = launch(&h, "late");
        h.answer_scheduled(late, || Some("late".into())).unwrap();
        assert_eq!(h.scheduled_reply(late).unwrap(), Some(Reply::Held));

        close(&h, how);
        let mut turns = 0;
        let mut sends = 0;
        let got = h
            .answer(&event("o"), &event("o"), now, |_| {
                turns += 1;
                Some("x".into())
            })
            .unwrap();
        assert_eq!(got, Reply::NotSent, "{how:?}");
        let got = h
            .answer_scheduled(brief, || {
                turns += 1;
                Some("x".into())
            })
            .unwrap();
        assert_eq!(got, Reply::NotSent, "{how:?}");
        assert_eq!(
            h.dispatch_result(brief).unwrap(),
            ("dispatch_failed".into(), Some("botsDisabled".into())),
            "{how:?}"
        );
        let (settled, error) = h.drain_replies(&event("e"), now, |_| {
            sends += 1;
            Submission::Accepted("r".into())
        });
        assert_eq!((settled, error.map(|f| f.code)), (vec![], None), "{how:?}");
        let refused = h.receive(&event("n"), &event("n"), now, Gate::Ready);
        assert_eq!(refused.unwrap_err().code, "bots_disabled", "{how:?}");
        assert_eq!((turns, sends), (0, 0), "{how:?}");
        // Receipt recovery and Stop are not new work.
        assert_eq!(
            h.confirm_reply(&event("u"), "proof").unwrap(),
            Reply::Delivered("proof".into()),
            "{how:?}"
        );
        h.cancel_history(late).unwrap();
        assert_eq!(h.scheduled_reply(late).unwrap(), Some(Reply::NotSent), "{how:?}");

        reopen(&h, how);
        let mut sent = vec![];
        let (_, error) = h.drain_replies(&event("e"), now, |held| {
            sent.push(held.body.clone());
            Submission::Accepted(format!("r{}", sent.len()))
        });
        assert!(error.is_none());
        assert_eq!(sent, ["held"], "{how:?}");
    }
}

struct Counting(Vec<String>);
impl Agent for Counting {
    fn answer(&mut self, ask: &Ask) -> Option<String> {
        self.0.push(ask.text.into());
        Some(format!("re: {}", ask.text))
    }
}
/// The bridge does not poll while the bot is closed, so nothing is taken from the
/// provider, and its schedules do not launch. Once open, both run as usual.
#[test]
fn a_closed_bot_neither_polls_nor_launches_from_the_bridge() {
    for how in [Close::Switch, Close::Team] {
        let (_d, h) = setup();
        let fake = fake_telegram::Fake::start();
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
        let mut b = Bridge::new(h.clone(), telegram, binding, vec![brief], NOW).unwrap();
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        fake.push(fake_telegram::dm(100, 1, 42, "hello", wall / 1000));
        let due = NOW + 170 * MINUTE;
        let mut agent = Counting(vec![]);

        close(&h, how);
        let got = b.step(&mut agent, wall, Duration::ZERO);
        assert_eq!(got, Err(StepError::Host("bots_disabled".into())), "{how:?}");
        assert_eq!(b.tick(&mut agent, due).unwrap(), Vec::<i64>::new(), "{how:?}");
        assert_eq!(fake.count("getUpdates"), 0, "{how:?}");
        assert!(agent.0.is_empty(), "{how:?}");
        assert!(fake.posted().is_empty(), "{how:?}");

        reopen(&h, how);
        b.step(&mut agent, wall, Duration::from_secs(1)).unwrap();
        assert_eq!(b.tick(&mut agent, due).unwrap().len(), 1, "{how:?}");
        assert_eq!(agent.0, ["hello", "morning brief"], "{how:?}");
        assert_eq!(
            fake.posted(),
            [(42, "re: hello".into()), (42, "re: morning brief".into())],
            "{how:?}"
        );
    }
}

/// A profile whose room belongs to a roster bot, created the way the app creates one.
fn roster() -> (tempfile::TempDir, Host, String) {
    let d = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    manage(&h, "bots.create", "local", 0, serde_json::json!({"name":"One"}));
    let bot = d
        .path()
        .join("bots/homes")
        .read_dir()
        .unwrap()
        .filter_map(|p| p.ok()?.file_name().into_string().ok())
        .find(|n| n.len() == 32)
        .unwrap();
    h.create_room("room", &bot).unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    (d, h, bot)
}
fn failed_because(d: &tempfile::TempDir) -> Vec<String> {
    let db = rusqlite::Connection::open(d.path().join("bots/bots.sqlite3")).unwrap();
    let mut query = db
        .prepare("SELECT reason FROM bot_replies WHERE state='failed' ORDER BY id")
        .unwrap();
    let reasons = query.query_map([], |r| r.get(0)).unwrap();
    reasons.collect::<Result<_, _>>().unwrap()
}
/// Review R1-04: a roster bot that is paused or removed is closed like a switched-off
/// one, with its own reason. The hand-off claim runs no hand-off, the stream admits
/// nothing and keeps its cursor, and the drain sends nothing.
#[test]
fn a_paused_or_removed_roster_bot_hands_off_nothing_and_admits_nothing() {
    use waing_bots_host::provider_routing::{Delivery, Message, Order, Poll};
    for (removed, code, reason) in [(false, "bot_paused", "botPaused"), (true, "bot_missing", "botRemoved")] {
        let (d, h, bot) = roster();
        let of = |id: &'static str, thread: &'static str| {
            let mut e = Event {
                thread,
                ..event(id)
            };
            e.actor.bot = bot.clone();
            e
        };
        let now = NOW + HOUR / 2;
        let (owed, kept, new) = (of("o", "thread"), of("h", "other"), of("n", "thread"));
        h.receive(&owed, &owed, now, Gate::Ready).unwrap();
        h.receive(&kept, &kept, now, Gate::Ready).unwrap();
        h.submit(&kept, &kept, now, || Submission::Held("held".into()))
            .unwrap();
        let mut poll = Poll::take(&h, &owed, Order::Increasing, now, now + HOUR).unwrap();

        if removed {
            manage(&h, "bots.delete", &bot, 1, serde_json::json!({"delete_folder":true}));
        } else {
            manage(&h, "bots.update", &bot, 1, serde_json::json!({"paused":true}));
        }
        let started = std::cell::Cell::new(0);
        let got = h
            .submit(&owed, &owed, now, || {
                started.set(started.get() + 1);
                Submission::Accepted("r".into())
            })
            .unwrap();
        assert_eq!(got, Reply::NotSent, "{code}");
        assert_eq!(failed_because(&d), [reason], "{code}");
        if !removed {
            let offered = Delivery {
                event: &new,
                current: &new,
                message: Message::Slack {
                    muted: false,
                    mentioned: false,
                    app: false,
                    via: false,
                    resume: false,
                },
                offset: 7,
                now,
            };
            let refused = poll.with_ack(
                offered,
                || {
                    started.set(started.get() + 1);
                    Submission::Accepted("r".into())
                },
                |_| started.set(started.get() + 1),
            );
            assert_eq!(refused.unwrap_err().code, code);
            assert_eq!(poll.cursor().unwrap(), 0, "the provider keeps the event");
        }
        let (settled, error) = h.drain_replies(&owed, now, |_| {
            started.set(started.get() + 1);
            Submission::Accepted("r".into())
        });
        assert_eq!((settled, error.map(|f| f.code)), (vec![], None), "{code}");
        assert_eq!(started.get(), 0, "{code}");
        if !removed {
            manage(&h, "bots.update", &bot, 2, serde_json::json!({"paused":false}));
            let mut sent = vec![];
            let (_, error) = h.drain_replies(&owed, now, |held| {
                sent.push(held.body.clone());
                Submission::Accepted("r".into())
            });
            assert!(error.is_none());
            assert_eq!(sent, ["held"]);
        }
    }
}
/// Review R1-08: a closed bot's bridge still settles deadlines, so a held reply that
/// can no longer go out does not read Held, with its run open, for as long as the
/// bot stays closed.
#[test]
fn a_closed_bots_bridge_still_settles_deadlines() {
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
    let mut b = Bridge::new(h.clone(), telegram, binding, vec![brief], NOW).unwrap();
    let due = NOW + 170 * MINUTE;
    let mut agent = Counting(vec![]);
    // The provider throttles the brief, so its answer is held.
    let run = b.tick(&mut agent, due).unwrap()[0];
    assert_eq!(h.scheduled_reply(run).unwrap(), Some(Reply::Held));
    close(&h, Close::Switch);
    // Two hours on, past the reply's deadline, with the bot still closed.
    assert_eq!(b.tick(&mut agent, due + 2 * HOUR).unwrap(), Vec::<i64>::new());
    assert_eq!(h.scheduled_reply(run).unwrap(), Some(Reply::Expired));
    assert_eq!(
        h.dispatch_result(run).unwrap(),
        ("dispatch_failed".into(), Some("replyExpired".into()))
    );
    assert!(fake.posted().is_empty());
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
