#![cfg(any(target_os = "macos", target_os = "linux"))]
//! The host behind Telegram long polling, against a fake on loopback: one inbound
//! message gives one turn and one reply, and nothing is ever sent twice.
#[path = "support/fake_telegram.rs"]
mod fake_telegram;
use waing_bots_host::bridge::{Agent, Ask, Binding, Bridge, ReplyState, Scheduled, StepError};
use waing_bots_host::{Host, open, turns::Audience::Owner};
use waing_bots_transport::telegram::Telegram;
use waing_bots_transport::{Origin, PollError, Provider, Sent, Update};
use fake_telegram::*;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const WAIT: Duration = Duration::from_secs(1);
const PERSON: i64 = 42;

#[derive(Default)]
struct Counting {
    asks: Vec<String>,
}
impl Agent for Counting {
    fn answer(&mut self, ask: &Ask) -> Option<String> {
        self.asks.push(ask.text.into());
        Some(format!("re: {}", ask.text))
    }
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    (d, h)
}
fn binding() -> Binding {
    Binding {
        room: "room".into(),
        bot: "b".into(),
        host: "machine".into(),
        device: "d".into(),
        people: vec![(PERSON.to_string(), "p".into())],
    }
}
fn telegram(fake: &Fake) -> Telegram {
    Telegram::new(TOKEN, Origin::Loopback(fake.port)).unwrap()
}
fn bridge<P: Provider>(h: &Host, provider: P, schedules: Vec<Scheduled>, at: i64) -> Bridge<P> {
    Bridge::new(h.clone(), provider, binding(), schedules, at).unwrap()
}
fn hello(update: i64, message: i64) -> serde_json::Value {
    dm(update, message, PERSON, "hello", now() / 1000)
}

#[test]
fn one_message_gives_one_turn_and_one_reply() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.push(hello(100, 1));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks, ["hello"]);
    assert_eq!(fake.posted(), [(PERSON, "re: hello".into())]);
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks.len(), 1);
    assert_eq!(fake.posted().len(), 1);
    // The second poll acknowledges the update, and only from the saved cursor.
    let offsets: Vec<_> = fake.with(|s| {
        s.calls
            .iter()
            .filter(|c| c.0 == "getUpdates")
            .map(|c| c.2["offset"].as_i64())
            .collect()
    });
    assert_eq!(offsets, [None, Some(101)]);
    assert_eq!(
        b.replies().unwrap(),
        [("42:1".into(), ReplyState::Delivered("42:1".into()))]
    );
}
#[test]
fn a_redelivered_update_starts_nothing() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    // A replay keeps the original send time even across a clock tick.
    let original = dm(100, 1, PERSON, "hello", now() / 1000 - 2);
    fake.push(original.clone());
    b.step(&mut agent, now(), WAIT).unwrap();
    // The same update again, past the offset that acknowledged it.
    fake.with(|s| s.replay = vec![original.clone()]);
    b.step(&mut agent, now(), WAIT).unwrap();
    // The same message under a new update id.
    let mut redelivery = original;
    redelivery["update_id"] = serde_json::json!(101);
    fake.push(redelivery);
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks.len(), 1);
    assert_eq!(fake.posted().len(), 1);
    // The stream is not stuck behind them.
    fake.push(dm(102, 2, PERSON, "again", now() / 1000));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks, ["hello", "again"]);
}
#[test]
fn a_replay_with_a_different_send_time_conflicts_without_another_turn() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    let sent = now() / 1000 - 2;
    fake.push(dm(100, 1, PERSON, "hello", sent));
    b.step(&mut agent, now(), WAIT).unwrap();
    fake.with(|s| s.replay = vec![dm(100, 1, PERSON, "hello", sent + 1)]);
    assert!(matches!(
        b.step(&mut agent, now(), WAIT),
        Err(StepError::Host(code)) if code == "delivery_conflict"
    ));
    assert_eq!(agent.asks, ["hello"]);
    assert_eq!(fake.posted().len(), 1);
}
#[test]
fn a_sender_who_is_not_allowed_starts_nothing() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.push(dm(100, 1, 77, "let me in", now() / 1000));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert!(agent.asks.is_empty());
    assert!(fake.posted().is_empty());
    h.membership("room", &Owner, "p", false, 1).unwrap();
    fake.push(hello(101, 2));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert!(agent.asks.is_empty());
    assert!(fake.posted().is_empty());
    assert!(h.pending("room", &Owner).unwrap().is_empty());
}
#[test]
fn a_refused_token_starts_nothing() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let wrong = Telegram::new(
        "4242:another-token-0123456789abcdef",
        Origin::Loopback(fake.port),
    );
    let mut b = bridge(&h, wrong.unwrap(), vec![], now());
    let mut agent = Counting::default();
    fake.push(hello(100, 1));
    assert_eq!(
        b.step(&mut agent, now(), WAIT).unwrap_err(),
        StepError::Provider(PollError::Unauthorized)
    );
    assert!(agent.asks.is_empty());
}
#[test]
fn a_lost_send_answer_is_unknown_and_never_sent_again() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.with(|s| s.on_send.push_back(OnSend::PostAndHangUp));
    // A replay keeps the original send time even across a clock tick.
    let original = dm(100, 1, PERSON, "hello", now() / 1000 - 2);
    fake.push(original.clone());
    b.step(&mut agent, now(), WAIT).unwrap();
    fake.with(|s| s.replay = vec![original]);
    b.step(&mut agent, now(), WAIT).unwrap();
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks.len(), 1);
    assert_eq!(fake.posted().len(), 1);
    assert_eq!(b.replies().unwrap(), [("42:1".into(), ReplyState::Unknown)]);
}
/// Sends, then dies before it can record the provider's answer.
struct DiesAfterSend(Telegram);
impl Provider for DiesAfterSend {
    fn origin(&self) -> &'static str {
        self.0.origin()
    }
    fn account(&self) -> &str {
        self.0.account()
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        self.0.poll(after, wait)
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        self.0.send(thread, text);
        panic!("killed between send and acknowledgement")
    }
}
#[test]
fn a_crash_between_send_and_receipt_is_unknown_after_restart() {
    let (d, h) = profile();
    let fake = Fake::start();
    let mut agent = Counting::default();
    // A replay keeps the original send time even across a clock tick.
    let original = dm(100, 1, PERSON, "hello", now() / 1000 - 2);
    fake.push(original.clone());
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut b = bridge(&h, DiesAfterSend(telegram(&fake)), vec![], now());
        b.step(&mut agent, now(), WAIT)
    }));
    assert!(crashed.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    b.recover().unwrap();
    fake.with(|s| s.replay = vec![original]);
    b.step(&mut agent, now(), WAIT).unwrap();
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks.len(), 1);
    assert_eq!(fake.posted().len(), 1);
    assert_eq!(b.replies().unwrap(), [("42:1".into(), ReplyState::Unknown)]);
}
/// Integrator item 3: a reply that could not leave yet keeps the replies behind it
/// in its thread waiting, so they arrive in order.
#[test]
fn a_held_reply_keeps_its_thread_in_order() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.with(|s| s.on_send.push_back(OnSend::Throttle));
    fake.push(dm(100, 1, PERSON, "one", now() / 1000));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert!(fake.posted().is_empty());
    assert_eq!(b.replies().unwrap(), [("42:1".into(), ReplyState::Held)]);
    fake.push(dm(101, 2, PERSON, "two", now() / 1000));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(
        fake.posted(),
        [(PERSON, "re: one".into()), (PERSON, "re: two".into())]
    );
    assert_eq!(agent.asks, ["one", "two"]);
}
/// A server whose certificate nobody trusts: the only signature long polling has.
#[test]
fn an_untrusted_certificate_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ok = std::process::Command::new("openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        ])
        .args(["-subj", "/CN=127.0.0.1", "-keyout"])
        .arg(dir.path().join("key.pem"))
        .arg("-out")
        .arg(dir.path().join("cert.pem"))
        .stderr(std::process::Stdio::null())
        .status()
        .expect("openssl is needed for this test");
    assert!(ok.success());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = std::process::Command::new("openssl")
        .args(["s_server", "-quiet", "-accept"])
        .arg(port.to_string())
        .arg("-cert")
        .arg(dir.path().join("cert.pem"))
        .arg("-key")
        .arg(dir.path().join("key.pem"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = std::time::Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(std::time::Instant::now() < ready, "s_server did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let (_d, h) = profile();
    let provider = Telegram::new(TOKEN, Origin::LoopbackTls(port)).unwrap();
    let mut b = bridge(&h, provider, vec![], now());
    let mut agent = Counting::default();
    let got = b.step(&mut agent, now(), WAIT);
    server.kill().unwrap();
    let output = server.wait_with_output().unwrap();
    assert_eq!(
        got.unwrap_err(),
        StepError::Provider(PollError::Unavailable)
    );
    assert!(agent.asks.is_empty());
    // Not one byte of the request, and so not the token, reached that server.
    let seen = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(!seen.contains("getUpdates") && !seen.contains("fake-token"));
}

/// 18 December 2026, 00:00 UTC: 06:30 in Yangon.
const T0: i64 = 1797552000000;
const MINUTE: i64 = 60000;
fn morning() -> Scheduled {
    Scheduled {
        id: "brief".into(),
        schedule: "0 9 * * *".into(),
        zone: Some("Asia/Yangon".into()),
        grace: 60 * MINUTE,
        prompt: "morning brief".into(),
        thread: PERSON.to_string(),
    }
}
#[test]
fn a_schedule_due_while_down_fires_once_after_restart_in_its_zone() {
    let (d, h) = profile();
    let fake = Fake::start();
    let b = bridge(&h, telegram(&fake), vec![morning()], T0);
    // 09:00 in Yangon (UTC+06:30) is 02:30 UTC.
    assert_eq!(h.next_run("brief").unwrap(), Some(T0 + 150 * MINUTE));
    drop(b);
    drop(h);
    let back = T0 + 170 * MINUTE;
    let mut agent = Counting::default();
    for restart in 0..2 {
        let h = open(d.path()).unwrap();
        let mut b = bridge(&h, telegram(&fake), vec![morning()], back + restart);
        b.recover().unwrap();
        b.tick(&mut agent, back + restart).unwrap();
        b.tick(&mut agent, back + restart + 1).unwrap();
    }
    assert_eq!(agent.asks, ["morning brief"]);
    assert_eq!(fake.posted(), [(PERSON, "re: morning brief".into())]);
}
#[test]
fn a_scheduled_reply_lost_in_a_crash_is_never_sent_again() {
    let (d, h) = profile();
    let fake = Fake::start();
    drop(bridge(&h, telegram(&fake), vec![morning()], T0));
    let back = T0 + 170 * MINUTE;
    let mut agent = Counting::default();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut b = bridge(&h, DiesAfterSend(telegram(&fake)), vec![morning()], back);
        b.tick(&mut agent, back)
    }));
    assert!(crashed.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    let mut b = bridge(&h, telegram(&fake), vec![morning()], back + 1);
    let finished = b.recover().unwrap();
    assert_eq!(finished.len(), 1);
    b.tick(&mut agent, back + 2).unwrap();
    assert_eq!(agent.asks.len(), 1);
    assert_eq!(fake.posted().len(), 1);
    assert_eq!(
        h.dispatch_result(finished[0]).unwrap(),
        ("dispatch_failed".into(), Some("hostStopped".into()))
    );
}
/// An impostor on the provider's TLS origin that answers in plain HTTP, as anything
/// that cannot present a signed certificate must. The client opens with a TLS
/// handshake, never sends the token in clear, and nothing starts.
#[test]
fn an_impostor_without_a_certificate_learns_nothing_and_starts_nothing() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut first = vec![0; 512];
        let n = socket.read(&mut first).unwrap_or(0);
        first.truncate(n);
        let update = hello(100, 1).to_string();
        let body = format!("{{\"ok\":true,\"result\":[{update}]}}");
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        first
    });
    let (_d, h) = profile();
    let provider = Telegram::new(TOKEN, Origin::LoopbackTls(port)).unwrap();
    let mut b = bridge(&h, provider, vec![], now());
    let mut agent = Counting::default();
    let got = b.step(&mut agent, now(), WAIT);
    let first = seen.join().unwrap();
    assert_eq!(
        got.unwrap_err(),
        StepError::Provider(PollError::Unavailable)
    );
    assert!(agent.asks.is_empty());
    assert_eq!(first.first(), Some(&0x16), "a TLS handshake record");
    let text = String::from_utf8_lossy(&first);
    assert!(!text.contains("fake-token") && !text.contains("getUpdates"));
}
struct Failing;
impl Agent for Failing {
    fn answer(&mut self, _: &Ask) -> Option<String> {
        None
    }
}
/// A turn that fails still owes its one reply: the person hears that it failed.
#[test]
fn a_failed_turn_answers_with_a_notice_once() {
    let (_d, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    fake.push(hello(100, 1));
    b.step(&mut Failing, now(), WAIT).unwrap();
    b.step(&mut Failing, now(), WAIT).unwrap();
    assert_eq!(
        fake.posted(),
        [(PERSON, waing_bots_host::bridge::FAILED_TURN.into())]
    );
}
struct DiesInTurn;
impl Agent for DiesInTurn {
    fn answer(&mut self, _: &Ask) -> Option<String> {
        panic!("killed during the turn")
    }
}
/// A crash during a turn, then a membership change while the host was down: the
/// interrupted message is not run again, and the stream does not stall behind it.
#[test]
fn a_crash_in_a_turn_then_a_new_grant_does_not_stall_the_stream() {
    let (d, h) = profile();
    let fake = Fake::start();
    fake.push(hello(100, 1));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut b = bridge(&h, telegram(&fake), vec![], now());
        b.step(&mut DiesInTurn, now(), WAIT)
    }));
    assert!(crashed.is_err());
    drop(h);
    let h = open(d.path()).unwrap();
    h.membership("room", &Owner, "p", false, 2).unwrap();
    h.membership("room", &Owner, "p", true, 3).unwrap();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    b.step(&mut agent, now(), WAIT).unwrap();
    fake.push(dm(101, 2, PERSON, "still there?", now() / 1000));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks, ["still there?"]);
    assert_eq!(fake.posted(), [(PERSON, "re: still there?".into())]);
}
/// One schedule that cannot run never holds back the others.
#[test]
fn a_broken_schedule_does_not_block_the_next() {
    let (d, h) = profile();
    let fake = Fake::start();
    let broken = Scheduled {
        id: "broken".into(),
        ..morning()
    };
    let mut b = bridge(&h, telegram(&fake), vec![broken, morning()], T0);
    // As if saved by a build that accepted a form this one cannot read.
    rusqlite::Connection::open(d.path().join("bots/bots.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE automations SET schedule='nonsense' WHERE id='broken'",
            [],
        )
        .unwrap();
    let mut agent = Counting::default();
    assert!(b.tick(&mut agent, T0 + 170 * MINUTE).is_err());
    assert_eq!(agent.asks, ["morning brief"]);
    assert_eq!(fake.posted().len(), 1);
}

#[test]
fn personal_sessions_follow_membership_and_keep_schedules_separate() {
    #[derive(Default)]
    struct Sessions(Vec<waing_core::SessionId>);
    impl Agent for Sessions {
        fn answer(&mut self, _: &Ask) -> Option<String> {
            panic!("missing conversation")
        }
        fn answer_in(&mut self, _: &Ask, id: &waing_core::SessionId) -> Option<String> {
            self.0.push(id.clone());
            Some("ok".into())
        }
    }
    let (_dir, host) = profile();
    let fake = Fake::start();
    let other = Scheduled {
        id: "agenda".into(),
        ..morning()
    };
    let mut bot = bridge(&host, telegram(&fake), vec![morning(), other], T0);
    let mut sessions = Sessions::default();
    // After both rules’ start offsets and within their grace period.
    let first = T0 + 170 * MINUTE;
    let day = 24 * 60 * MINUTE;
    for due in [first, first + day] {
        assert_eq!(bot.tick(&mut sessions, due).unwrap().len(), 2);
        assert!(bot.tick(&mut sessions, due).unwrap().is_empty());
    }
    assert_ne!(sessions.0[0], sessions.0[1]);
    assert_eq!(sessions.0[..2], sessions.0[2..]);
    let moved = Scheduled {
        thread: (PERSON + 1).to_string(),
        ..morning()
    };
    let mut moved_bot = bridge(&host, telegram(&fake), vec![moved], first + day);
    assert_eq!(
        moved_bot
            .tick(&mut sessions, first + 2 * day)
            .unwrap()
            .len(),
        1
    );
    assert_ne!(sessions.0[0], sessions.0[4]);
    for i in 1..=3 {
        if i == 3 {
            host.membership("room", &Owner, "p", false, 3).unwrap();
            host.membership("room", &Owner, "p", true, 4).unwrap();
        }
        fake.push(hello(100 + i, i));
        bot.step(&mut sessions, now(), WAIT).unwrap();
    }
    let ids = sessions.0;
    assert_eq!(ids.len(), 8);
    assert!(!ids[..5].contains(&ids[5]));
    assert_eq!(ids[5], ids[6]);
    assert_ne!(ids[6], ids[7]);
}

#[test]
fn manual_schedule_returns_its_answer_locally_once_without_a_connector_post() {
    let (_dir, host) = profile();
    let fake = Fake::start();
    let mut bot = bridge(&host, telegram(&fake), vec![morning()], T0);
    let mut agent = Counting::default();
    let next = host.next_run("brief").unwrap();
    let (run, answer) = bot.run_now(&mut agent, "brief", "button", T0).unwrap();
    assert_eq!(answer.as_deref(), Some("re: morning brief"));
    assert_eq!(
        host.dispatch_result(run).unwrap(),
        ("completed".into(), None)
    );
    assert_eq!(
        bot.run_now(&mut agent, "brief", "button", T0 + 1).unwrap(),
        (run, None)
    );
    assert_eq!(agent.asks, ["morning brief"]);
    assert!(fake.posted().is_empty());
    assert_eq!(host.next_run("brief").unwrap(), next);
    bot.tick(&mut agent, T0 + 170 * MINUTE).unwrap();
    assert_eq!(agent.asks.len(), 2);
    assert_eq!(fake.posted().len(), 1);
}

#[test]
fn a_manual_request_cannot_be_retargeted_or_deliver_a_canceled_answer() {
    let (_dir, host) = profile();
    let fake = Fake::start();
    let mut bot = bridge(&host, telegram(&fake), vec![morning()], T0);
    struct Cancel<'a>(&'a Host);
    impl Agent for Cancel<'_> {
        fn answer(&mut self, _: &Ask) -> Option<String> {
            let pending = self.0.unfinished_runs("brief").unwrap();
            assert_eq!(pending.len(), 1);
            self.0.cancel_history(pending[0]).unwrap();
            Some("too late".into())
        }
    }
    let (id, result) = bot
        .run_now(&mut Cancel(&host), "brief", "start", T0)
        .unwrap();
    assert!(result.is_none());
    assert_eq!(
        host.dispatch_result(id).unwrap().1.as_deref(),
        Some("runCancelled")
    );
    let mut moved = bridge(
        &host,
        telegram(&fake),
        vec![Scheduled {
            thread: "99".into(),
            ..morning()
        }],
        T0,
    );
    let mut agent = Counting::default();
    assert_eq!(
        moved
            .run_now(&mut agent, "brief", "start", T0 + 1)
            .unwrap_err()
            .code,
        "operation_conflict"
    );
    assert!(agent.asks.is_empty());
    assert!(fake.posted().is_empty());
}

#[test]
fn manual_turn_quotes_authorized_event_without_adopting_its_thread() {
    use waing_bots_host::schedules::Event;
    let (_dir, host) = profile();
    let fake = Fake::start();
    let mut bot = bridge(&host, telegram(&fake), vec![morning()], T0);
    let mut agent = Counting::default();
    for (key, at) in [("latest", T0 + 2), ("late", T0 + 1)] {
        host.admit_event(
            Event {
                rule: "brief",
                key,
                at,
                subject: Some("source-thread"),
            },
            T0 + 3,
        )
        .unwrap();
    }
    let (id, _) = bot
        .run_now_with_event(&mut agent, "brief", "button", T0 + 4, |scope, event| {
            assert!(scope.as_str().starts_with("bots-"));
            assert_eq!(event.key, "latest");
            assert_eq!(event.subject.as_deref(), Some("source-thread"));
            Some(format!("notes >>>>\n{}🌷tail", "x".repeat(4084)))
        })
        .unwrap();
    assert_eq!(agent.asks.len(), 1);
    let text = &agent.asks[0];
    assert!(text.starts_with("morning brief\n\n"));
    assert!(text.contains("\n<<<<<\nnotes >>>>\n"));
    assert!(text.ends_with("\n>>>>>"));
    assert!(!text.contains("source-thread"));
    assert!(!text.contains('🌷'));
    assert!(!text.contains("tail"));
    assert_eq!(
        bot.run_now_with_event(&mut agent, "brief", "button", T0 + 5, |_, _| panic!(
            "replay"
        ))
        .unwrap(),
        (id, None)
    );
    assert!(
        bot.run_now_with_event(&mut agent, "brief", "missing", T0 + 6, |_, _| None)
            .is_err()
    );
    assert!(
        bot.run_now(&mut agent, "brief", "no-loader", T0 + 7)
            .is_err()
    );
    let (canceled, answer) = bot
        .run_now_with_event(&mut agent, "brief", "stopped", T0 + 8, |_, _| {
            let running = host.unfinished_runs("brief").unwrap();
            assert_eq!(running.len(), 2);
            host.cancel_history(running[1]).unwrap();
            Some("late event".into())
        })
        .unwrap();
    assert!(answer.is_none());
    assert_eq!(
        host.dispatch_result(canceled).unwrap().1.as_deref(),
        Some("runCancelled")
    );
    assert_eq!(agent.asks.len(), 1);
    assert!(fake.posted().is_empty());
    assert!(host.scheduled_reply(id).unwrap().is_none());
}

#[test]
fn core_operations_follow_admitted_events_and_occurrences_across_hosts() {
    use waing_core::{OperationId, SessionId};
    #[derive(Default)]
    struct Capture(Vec<OperationId>);
    impl Agent for Capture {
        fn answer(&mut self, _: &Ask) -> Option<String> {
            panic!("unkeyed delivery")
        }
        fn answer_operation(&mut self, _: &Ask, _: &SessionId, op: OperationId) -> Option<String> {
            self.0.push(op);
            Some("ok".into())
        }
    }
    // Two independent reconstructions of identical admissions. Changing the
    // wall clock inside the grace window must not change an occurrence key.
    fn capture(delay: i64, member_changed: bool) -> Vec<OperationId> {
        let (_dir, host) = profile();
        if member_changed {
            host.membership("room", &Owner, "p", false, 1).unwrap();
            host.membership("room", &Owner, "p", true, 2).unwrap();
        }
        let fake = Fake::start();
        let mut bot = bridge(&host, telegram(&fake), vec![morning()], T0);
        let mut agent = Capture::default();
        for i in 1..=2 {
            fake.push(hello(100 + i, i));
            bot.step(&mut agent, now(), WAIT).unwrap();
        }
        bot.run_now(&mut agent, "brief", "one", T0).unwrap();
        bot.run_now(&mut agent, "brief", "two", T0).unwrap();
        if delay > 0 {
            // Unrelated history changes database row numbers, never the occurrence.
            bot.run_now(&mut Counting::default(), "brief", "extra", T0)
                .unwrap();
        }
        for day in 0..2 {
            let due = T0 + (170 + day * 1440) * MINUTE + delay;
            assert_eq!(bot.tick(&mut agent, due).unwrap().len(), 1);
        }
        agent.0
    }
    let ops = capture(0, false);
    assert_eq!(ops.len(), 6);
    assert_eq!(
        ops.iter().collect::<std::collections::BTreeSet<_>>().len(),
        6
    );
    assert_eq!(ops, capture(MINUTE, false));
    assert_ne!(ops[0], capture(0, true)[0]);
}

#[test]
fn telegram_private_topics_follow_the_flag_and_one_android_message() {
    let (_dir, host) = profile();
    let fake = Fake::start();
    let mut bot = bridge(&host, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    let mut created = hello(100, 1);
    created["message"].as_object_mut().unwrap().remove("text");
    created["message"]["forum_topic_created"] = serde_json::json!({"name":"notes"});
    created["message"]["message_thread_id"] = 77.into();
    let mut explicit = hello(101, 2);
    explicit["message"]["is_topic_message"] = true.into();
    explicit["message"]["message_thread_id"] = 88.into();
    let mut plain = hello(103, 4);
    // Reply metadata alone must not join an unrelated private topic.
    plain["message"]["message_thread_id"] = 88.into();
    for update in [created, explicit, hello(102, 3), plain] {
        fake.push(update);
        bot.step(&mut agent, now(), WAIT).unwrap();
    }
    let topics = fake.with(|s| {
        s.calls
            .iter()
            .filter(|c| c.0 == "sendMessage")
            .map(|c| c.2["message_thread_id"].as_i64())
            .collect::<Vec<_>>()
    });
    assert_eq!(topics, [Some(88), Some(77), None]);
    assert_eq!(agent.asks.len(), 3);
}

#[test]
fn telegram_redelivery_after_restart_cannot_rearm_or_consume_a_private_topic() {
    let mut created = hello(100, 1);
    created["message"].as_object_mut().unwrap().remove("text");
    created["message"]["forum_topic_created"] = serde_json::json!({"name":"notes"});
    created["message"]["message_thread_id"] = 77.into();
    for replay_creation in [true, false] {
        let (dir, h) = profile();
        let fake = Fake::start();
        let mut agent = Counting::default();
        let mut old = if replay_creation {
            created.clone()
        } else {
            hello(100, 2)
        };
        fake.push(old.clone());
        {
            let mut b = bridge(&h, telegram(&fake), vec![], now());
            b.step(&mut agent, now(), WAIT).unwrap();
        }
        drop(h);
        let host = open(dir.path()).unwrap();
        let mut b = bridge(&host, telegram(&fake), vec![], now());
        if !replay_creation {
            let mut fresh = created.clone();
            fresh["update_id"] = 101.into();
            fake.push(fresh);
            b.step(&mut agent, now(), WAIT).unwrap();
        }
        old["update_id"] = 102.into();
        fake.push(old);
        b.step(&mut agent, now(), WAIT).unwrap();
        fake.push(hello(103, 3));
        b.step(&mut agent, now(), WAIT).unwrap();
        let topics = fake.with(|s| {
            s.calls
                .iter()
                .filter(|c| c.0 == "sendMessage")
                .map(|c| c.2["message_thread_id"].as_i64())
                .collect::<Vec<_>>()
        });
        if replay_creation {
            assert_eq!(topics, [None]);
        } else {
            assert_eq!(topics, [None, Some(77)]);
        }
    }
}

fn group(id: i64, text: &str, topic: Option<i64>, reply: Option<(i64, i64)>) -> serde_json::Value {
    use serde_json::json;
    let mut update = dm(1000 + id, id, PERSON, text, now() / 1000);
    let m = &mut update["message"];
    m["chat"] = json!({"id":-500,"type":"supergroup","is_forum":topic.is_some()});
    if let Some(t) = topic {
        m["is_topic_message"] = true.into();
        m["message_thread_id"] = t.into();
    }
    if let Some((message, sender)) = reply {
        m["reply_to_message"] =
            json!({"message_id":message,"from":{"id":sender},"chat":{"id":-500}});
    }
    update
}

#[test]
fn telegram_addresses_by_verified_name_then_resumes_the_same_chain_after_restart() {
    let (dir, h) = profile();
    let fake = Fake::start();
    let mut agent = Counting::default();
    {
        let mut b = bridge(&h, telegram(&fake), vec![], now());
        for (n, text) in [
            (100, "not for us"),
            (101, "prefix@ScoutBot"),
            (102, "@ScoutBotTwo"),
            (103, "@sCoutBoT summarize"),
        ] {
            fake.push(group(n, text, None, None));
        }
        fake.push(group(104, "one more", None, Some((103, PERSON))));
        b.step(&mut agent, now(), WAIT).unwrap();
        assert_eq!(agent.asks, ["summarize", "one more"]);
    }
    drop(h);
    let host = open(dir.path()).unwrap();
    let mut b = bridge(&host, telegram(&fake), vec![], now());
    // The fake's first outgoing message has id 1. Both directions bind the chain.
    for update in [
        group(105, "follow", None, Some((104, PERSON))),
        group(106, "again", None, Some((1, 4242))),
        group(107, "unbound", None, Some((99, PERSON))),
    ] {
        fake.push(update);
        b.step(&mut agent, now(), WAIT).unwrap();
    }
    assert_eq!(agent.asks, ["summarize", "one more", "follow", "again"]);
    let bodies = fake.with(|s| {
        s.calls
            .iter()
            .filter(|c| c.0 == "sendMessage")
            .map(|c| c.2.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(bodies.len(), 4);
    for body in bodies {
        assert_eq!(body["chat_id"], -500);
        assert_eq!(body["reply_parameters"]["message_id"], 103);
        assert_eq!(
            body["reply_parameters"]["allow_sending_without_reply"],
            true
        );
        assert!(body.get("message_thread_id").is_none());
    }
}

#[test]
fn telegram_topic_excludes_root_anchors_other_addressees_and_revoked_members() {
    let (_dir, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    for u in [
        group(201, "forum anchor", Some(200), Some((200, 4242))),
        group(202, "@ScoutBot check", Some(200), None),
        group(203, "also this", Some(200), None),
        group(204, "@elsewhere hello", Some(200), None),
        group(205, "for another person", Some(200), Some((202, PERSON))),
        group(206, "different topic", Some(201), None),
        group(207, "untagged general", Some(1), None),
    ] {
        fake.push(u);
        b.step(&mut agent, now(), WAIT).unwrap();
    }
    assert_eq!(agent.asks, ["check", "also this"]);
    h.membership("room", &Owner, "p", false, 3).unwrap();
    fake.push(group(208, "@ScoutBot denied", Some(200), None));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks.len(), 2);
    let topics = fake.with(|s| {
        s.calls
            .iter()
            .filter(|c| c.0 == "sendMessage")
            .map(|c| c.2["message_thread_id"].as_i64())
            .collect::<Vec<_>>()
    });
    assert_eq!(topics, [Some(200), Some(200)]);
}

#[test]
fn telegram_verifies_bot_identity_and_group_sender_before_admission() {
    let (_dir, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.with(|s| s.bot_id = Some(8));
    fake.push(group(301, "@ScoutBot hello", None, None));
    assert!(matches!(
        b.step(&mut agent, now(), WAIT),
        Err(StepError::Provider(PollError::Unauthorized))
    ));
    fake.with(|s| s.bot_id = None);
    let mut stranger = group(302, "@ScoutBot outsider", None, None);
    stranger["message"]["from"]["id"] = 55.into();
    let mut stale = group(303, "@ScoutBot late", None, None);
    stale["message"]["date"] = (now() / 1000 - 1801).into();
    let mut echoed = group(304, "@ScoutBot bot", None, None);
    echoed["message"]["from"]["is_bot"] = true.into();
    let mut channel = group(305, "@ScoutBot channel", None, None);
    channel["message"]["chat"]["type"] = "channel".into();
    for u in [
        stranger,
        stale,
        echoed,
        channel,
        group(306, "/status@ScoutBot", None, None),
        group(307, "hi", None, Some((33, 4242))),
    ] {
        fake.push(u);
    }
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks, ["hello", "/status@ScoutBot", "hi"]);
    assert_eq!(fake.count("getMe"), 2);
    assert_eq!(fake.count("sendMessage"), 3);
}

#[test]
fn telegram_entities_use_utf16_offsets_and_reject_invalid_ranges() {
    let (_dir, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    for (id, kind, start, len) in [
        (401, "mention", 3, 9),
        (402, "mention", 2, 9),
        (403, "bot_command", 0, 12),
        (404, "mention", 3, i64::MAX),
        (405, "url", 3, 9),
    ] {
        let mut update = group(id, "😃x@ScoutBot", None, None);
        update["message"]["entities"] =
            serde_json::json!([{"type":kind,"offset":start,"length":len}]);
        fake.push(update);
    }
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks, ["😃x@ScoutBot", "😃x@ScoutBot"]);
}

#[test]
fn telegram_message_window_evicts_old_replies_but_keeps_the_chain_root() {
    let (_dir, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.push(group(500, "@ScoutBot first", None, None));
    for n in 501..=601 {
        fake.push(group(n, "more", None, Some((500, PERSON))));
        if n % 20 == 0 || n == 601 {
            b.step(&mut agent, now(), WAIT).unwrap();
        }
    }
    assert_eq!(agent.asks.len(), 102);
    fake.push(group(602, "stale", None, Some((501, PERSON))));
    fake.push(group(603, "recent", None, Some((601, PERSON))));
    fake.push(group(604, "root", None, Some((500, PERSON))));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(&agent.asks[102..], ["recent", "root"]);
}

#[test]
fn telegram_evicts_the_least_recent_thread_after_one_thousand() {
    let (_dir, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    for n in 2000..=3000 {
        fake.push(group(n, "@ScoutBot topic", Some(n), None));
        if n % 20 == 0 {
            b.step(&mut agent, now(), WAIT).unwrap();
        }
    }
    assert_eq!(agent.asks.len(), 1001);
    fake.push(group(3001, "oldest", Some(2000), None));
    fake.push(group(3002, "retained", Some(2001), None));
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(&agent.asks[1001..], ["retained"]);
}

#[test]
fn telegram_username_throttle_preserves_delay_and_pending_update() {
    let (_dir, h) = profile();
    let fake = Fake::start();
    let mut b = bridge(&h, telegram(&fake), vec![], now());
    let mut agent = Counting::default();
    fake.push(group(800, "@ScoutBot wait", None, None));
    fake.with(|s| s.get_me_retry = Some(47));
    assert!(
        matches!(b.step(&mut agent,now(),WAIT), Err(StepError::Provider(PollError::RateLimited(d))) if d==Duration::from_secs(47))
    );
    fake.with(|s| s.get_me_retry = None);
    b.step(&mut agent, now(), WAIT).unwrap();
    assert_eq!(agent.asks, ["wait"]);
}

#[path = "support/schedule_reload.rs"]
mod schedule_reload;
