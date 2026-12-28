#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Crash cuts at every durable step of the reply record's state table
//! (docs/superpowers/specs/2026-12-18-wp7b-reply-record.md). This test binary runs
//! itself as a child process, which kills itself with SIGKILL at the named point.
//! The parent then opens the same profile, reads the record, recovers and drains,
//! and checks that nothing was sent twice.
use waing_bots_host::outbox::{Reply, Submission};
use waing_bots_host::provider_routing::{Confirmation, Delivery, Message, Order, Poll};
use waing_bots_host::schedules::{Admission, Rule};
use waing_bots_host::{Host, ingress::Event, open, turns::Audience::Owner};
use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
use std::path::Path;

const NOW: i64 = 1797552000000;
const HOUR: i64 = 3600000;
const SEND: Message = Message::Slack {
    muted: false,
    mentioned: false,
    app: false,
    via: false,
    resume: false,
};
fn event() -> Event<'static> {
    Event {
        actor: waing_bots_wire::Actor {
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
        expires: NOW + HOUR,
    }
}
/// The provider: every send it takes is a line in this file.
fn sent(root: &Path) -> usize {
    std::fs::read_to_string(root.join("sent.log"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}
fn provider(root: &Path, body: &str) -> Submission {
    use std::io::Write;
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("sent.log"))
        .unwrap();
    writeln!(log, "{body}").unwrap();
    log.sync_all().unwrap();
    Submission::Accepted(format!("receipt-{}", sent(root)))
}
fn die(at: &str, cut: &str) {
    if at == cut {
        unsafe { nix::libc::kill(nix::libc::getpid(), nix::libc::SIGKILL) };
        // The kill is not instant: this thread can run on until the process is torn
        // down. Nothing past the cut may happen, so wait here for the end.
        loop {
            std::thread::park();
        }
    }
}
/// The child's whole run: one chat message, then one schedule, cut at `cut`.
fn child(root: &Path, cut: &str) {
    let h = open(root).unwrap();
    let e = event();
    let mut poll = Poll::take(&h, &e, Order::Increasing, NOW, NOW + HOUR).unwrap();
    let batch = [Delivery {
        event: &e,
        current: &e,
        message: SEND,
        offset: 100,
        now: NOW,
    }];
    let (_, error) = poll.answer_all(
        &batch,
        |_, text| {
            die("answering", cut);
            Some(format!("re: {text}"))
        },
        |_, c| {
            if let Confirmation::Received(_) = c {
                die("owed", cut);
            }
        },
    );
    assert!(error.is_none());
    die("held", cut);
    let (_, error) = h.drain_replies(&e, NOW, |held| {
        die("sending", cut);
        let got = provider(root, &held.body);
        die("sent", cut);
        got
    });
    assert!(error.is_none());
    die("delivered", cut);
    let Admission::Launch(run) = h.run_due("brief", NOW + HOUR / 2).unwrap() else {
        panic!("not launched")
    };
    die("launched", cut);
    h.owe_scheduled(run, &e, "thread", NOW + HOUR).unwrap();
    die("run owed", cut);
    h.answer_scheduled(run, || {
        die("run answering", cut);
        Some("brief".into())
    })
    .unwrap();
    die("run held", cut);
    let (_, error) = h.drain_replies(&e, NOW + HOUR / 2, |held| {
        die("run sending", cut);
        let got = provider(root, &held.body);
        die("run sent", cut);
        got
    });
    assert!(error.is_none());
    die("run delivered", cut);
}
/// A second send right behind the first in its thread: the two share one reply.
fn joined() -> Event<'static> {
    Event {
        id: "f",
        body: "more",
        ..event()
    }
}
fn pair<'a>(a: &'a Event<'a>, b: &'a Event<'a>, now: i64) -> [Delivery<'a>; 2] {
    [(a, 100), (b, 101)].map(|(event, offset)| Delivery {
        event,
        current: event,
        message: SEND,
        offset,
        now,
    })
}
/// The hand-off path (T5, T7): two joined sends handed to a route that sends from
/// its callback, cut at `cut`.
fn child_handoff(root: &Path, cut: &str) {
    let h = open(root).unwrap();
    let (a, b) = (event(), joined());
    let mut poll = Poll::take(&h, &a, Order::Increasing, NOW, NOW + HOUR).unwrap();
    let (_, error) = poll.deliver_all(&pair(&a, &b, NOW), |_| {
        die("handoff sending", cut);
        let got = provider(root, "answer");
        die("handoff sent", cut);
        got
    });
    assert!(error.is_none());
    die("handoff delivered", cut);
}
#[test]
#[ignore = "run by the cut tests as their child process"]
fn cut_child() {
    let root = std::env::var_os("CUT_ROOT").unwrap();
    let cut = std::env::var("CUT_AT").unwrap();
    if cut.starts_with("handoff") {
        child_handoff(Path::new(&root), &cut);
    } else {
        child(Path::new(&root), &cut);
    }
}
/// A fresh profile, run by a child process killed at `cut`.
fn killed_at(cut: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    {
        let h = open(d.path()).unwrap();
        h.create_room("room", "b").unwrap();
        h.sharing(&Owner, true, true).unwrap();
        h.membership("room", &Owner, "p", true, 0).unwrap();
        h.save_rule(
            &Rule {
                id: "brief",
                schedule: Some("0 * * * *"),
                zone: Some("UTC"),
                grace: HOUR,
                enabled: true,
            },
            NOW - 1,
        )
        .unwrap();
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cut_child", "--ignored", "--test-threads=1"])
        .env("CUT_ROOT", d.path())
        .env("CUT_AT", cut)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(nix::libc::SIGKILL), "{cut}: {status:?}");
    d
}
/// What the chat record reads after the restart, and the sends so far.
fn chat(h: &Host) -> Reply {
    let owed = h.reply_records(&event()).unwrap();
    assert_eq!(owed.len(), 1);
    let Some(chat) = owed.into_iter().find(|o| o.event == "e") else {
        panic!("no chat record")
    };
    chat.reply
}
/// Drain after the restart and count what went out in total.
fn drain_after(h: &Host, root: &Path, now: i64) -> usize {
    let (_, error) = h.drain_replies(&event(), now, |held| provider(root, &held.body));
    assert!(error.is_none());
    sent(root)
}

#[test]
fn killed_after_admission_reads_not_sent_and_never_runs_again() {
    let d = killed_at("owed");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::NotSent);
    let mut p = Poll::take(&h, &event(), Order::Increasing, NOW + 1, NOW + HOUR).unwrap();
    assert_eq!(p.acknowledged().unwrap(), Some(100));
    // The provider never heard the acknowledgement and offers the update again: it
    // is confirmed again, and no turn runs for it.
    let e = event();
    let again = Delivery {
        event: &e,
        current: &e,
        message: SEND,
        offset: 100,
        now: NOW + 1,
    };
    let (mut turns, mut confirmed) = (0, 0);
    let (steps, error) = p.answer_all(
        &[again],
        |_, _| {
            turns += 1;
            Some("late".into())
        },
        |_, c| {
            if let Confirmation::Received(_) = c {
                confirmed += 1;
            }
        },
    );
    assert!(error.is_none());
    assert!(steps.is_empty());
    assert_eq!((turns, confirmed), (0, 1));
    assert_eq!(chat(&h), Reply::NotSent);
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 0);
}
#[test]
fn killed_in_the_turn_reads_not_sent() {
    let d = killed_at("answering");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::NotSent);
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 0);
}
#[test]
fn killed_with_the_answer_held_sends_it_once_after_restart() {
    let d = killed_at("held");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Held);
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 1);
    assert_eq!(drain_after(&h, d.path(), NOW + 3), 1);
    assert_eq!(chat(&h), Reply::Delivered("receipt-1".into()));
}
#[test]
fn killed_before_the_provider_call_reads_unknown_and_never_sends() {
    let d = killed_at("sending");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Unknown);
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 0);
}
#[test]
fn killed_after_the_provider_took_it_reads_unknown_and_never_resends() {
    let d = killed_at("sent");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Unknown);
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 1);
    assert_eq!(
        h.confirm_reply(&event(), "receipt-1").unwrap(),
        Reply::Delivered("receipt-1".into())
    );
}
#[test]
fn killed_after_delivery_reads_delivered() {
    let d = killed_at("delivered");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Delivered("receipt-1".into()));
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 1);
}
/// Offer both joined sends again after the restart, with a hand-off that must not
/// run. The first is below the cursor and skipped; the second reads the shared record.
fn offered_again(h: &Host) -> Vec<waing_bots_host::provider_routing::Step> {
    let (a, b) = (event(), joined());
    let mut p = Poll::take(h, &a, Order::Increasing, NOW + 1, NOW + HOUR).unwrap();
    let (steps, error) = p.deliver_all(&pair(&a, &b, NOW + 1), |_| panic!("handed off again"));
    assert!(error.is_none());
    steps
}
fn shared(reply: Reply) -> Vec<waing_bots_host::provider_routing::Step> {
    use waing_bots_host::{ingress::Ack, provider_routing::Step};
    vec![Step::Done(Ack::Duplicate(1), Some(reply))]
}
#[test]
fn a_hand_off_killed_before_the_provider_call_reads_unknown_and_never_sends() {
    let d = killed_at("handoff sending");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Unknown);
    assert_eq!(offered_again(&h), shared(Reply::Unknown));
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 0);
}
#[test]
fn a_hand_off_killed_after_the_provider_took_it_reads_unknown_and_never_resends() {
    let d = killed_at("handoff sent");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Unknown);
    assert_eq!(offered_again(&h), shared(Reply::Unknown));
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 1);
    // A verified receipt settles it for both sends.
    assert_eq!(
        h.confirm_reply(&joined(), "receipt-1").unwrap(),
        Reply::Delivered("receipt-1".into())
    );
    assert_eq!(chat(&h), Reply::Delivered("receipt-1".into()));
}
#[test]
fn a_hand_off_killed_after_delivery_reads_delivered_for_both_sends() {
    let d = killed_at("handoff delivered");
    let h = open(d.path()).unwrap();
    assert_eq!(chat(&h), Reply::Delivered("receipt-1".into()));
    // Both sends were finished before the kill, so both are below the cursor.
    assert!(offered_again(&h).is_empty());
    assert_eq!(
        h.submit(&joined(), &joined(), NOW + 2, || panic!("handed off again")).unwrap(),
        Reply::Delivered("receipt-1".into())
    );
    assert_eq!(drain_after(&h, d.path(), NOW + 2), 1);
}
/// A schedule cut: the run's result after recovery, its reply, and the sends.
fn schedule_cut(cut: &str) -> (tempfile::TempDir, Host, (String, Option<String>), Option<Reply>) {
    let d = killed_at(cut);
    let h = open(d.path()).unwrap();
    let runs = h.finish_ownerless_runs().unwrap();
    let run = 1;
    assert!(runs.len() <= 1);
    let result = h.dispatch_result(run).unwrap();
    let reply = h.scheduled_reply(run).unwrap();
    (d, h, result, reply)
}
fn stopped() -> (String, Option<String>) {
    ("dispatch_failed".into(), Some("hostStopped".into()))
}
#[test]
fn a_run_killed_before_it_owes_a_reply_is_stopped() {
    let (d, h, result, reply) = schedule_cut("launched");
    assert_eq!((result, reply), (stopped(), None));
    assert_eq!(drain_after(&h, d.path(), NOW + HOUR / 2 + 1), 1);
}
#[test]
fn a_run_killed_with_its_reply_owed_or_answering_is_stopped_and_sends_nothing() {
    for cut in ["run owed", "run answering"] {
        let (d, h, result, reply) = schedule_cut(cut);
        assert_eq!((result, reply), (stopped(), Some(Reply::NotSent)), "{cut}");
        assert_eq!(drain_after(&h, d.path(), NOW + HOUR / 2 + 1), 1, "{cut}");
    }
}
#[test]
fn a_run_killed_with_its_reply_held_sends_it_once_and_completes() {
    let (d, h, result, reply) = schedule_cut("run held");
    assert_eq!(result, ("running".into(), None));
    assert_eq!(reply, Some(Reply::Held));
    assert_eq!(drain_after(&h, d.path(), NOW + HOUR / 2 + 1), 2);
    assert_eq!(drain_after(&h, d.path(), NOW + HOUR / 2 + 2), 2);
    assert_eq!(h.dispatch_result(1).unwrap(), ("completed".into(), None));
}
#[test]
fn a_run_killed_while_its_reply_is_sent_reads_unknown_and_never_resends() {
    for (cut, total) in [("run sending", 1), ("run sent", 2)] {
        let (d, h, result, reply) = schedule_cut(cut);
        assert_eq!((result, reply), (stopped(), Some(Reply::Unknown)), "{cut}");
        assert_eq!(drain_after(&h, d.path(), NOW + HOUR / 2 + 1), total, "{cut}");
    }
}
#[test]
fn a_run_killed_after_delivery_has_completed() {
    let (d, h, result, reply) = schedule_cut("run delivered");
    assert_eq!(result, ("completed".into(), None));
    assert_eq!(reply, Some(Reply::Delivered("receipt-2".into())));
    assert_eq!(drain_after(&h, d.path(), NOW + HOUR / 2 + 1), 2);
}
