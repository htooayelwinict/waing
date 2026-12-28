//! Slack uses the team/channel/thread/bot IDs and human-vs-app case from
//! connector-cloud/connector-thread-mute.test.ts, with direct Socket Mode envelopes.
mod support;
use waing_bots_transport::{Origin, PollError, Provider, Sender, Sent, rest::SendDetail, slack::Slack};
use serde_json::{Value, json};
use std::{net::TcpListener, thread, time::Duration};
use support::{Fake, reply};
use tungstenite::{Message, accept};

const NOW: i64 = 1_800_000_000;
const WAIT: Duration = Duration::from_secs(5);
const THREAD: &str = "T1:C1:1800000000.000100:U0BOT";

fn client(origin: Origin) -> Slack {
    Slack::new(
        "xapp-fixture",
        "xoxb-fixture",
        "A1",
        "T1",
        "U0BOT",
        &["U1"],
        origin,
    )
    .unwrap()
}
fn auth() -> Option<String> {
    reply(200, "", r#"{"ok":true,"team_id":"T1","user_id":"U0BOT"}"#)
}
fn envelope(id: &str) -> Value {
    json!({"type":"events_api","envelope_id":id,"payload":{
      "type":"event_callback","team_id":"T1","api_app_id":"A1","event_id":"Ev001","event_time":NOW,
      "event":{"type":"app_mention","user":"U1","text":"<@U0BOT> hello","ts":"1800000000.000200","thread_ts":"1800000000.000100","channel":"C1"}}})
}
fn socket(events: Vec<Value>) -> (Option<String>, thread::JoinHandle<()>) {
    scripted_socket(events, true, Duration::ZERO)
}
fn scripted_socket(
    events: Vec<Value>,
    expect_ack: bool,
    delay: Duration,
) -> (Option<String>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "ws://{}/link/?ticket=fixture",
        listener.local_addr().unwrap()
    );
    let worker = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut ws = accept(stream).unwrap();
        ws.send(Message::Text(r#"{"type":"hello"}"#.into()))
            .unwrap();
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        for event in events {
            ws.send(Message::Text(event.to_string().into())).unwrap();
            if !expect_ack {
                // The client must drop the socket, not ack or hold this delivery open.
                use std::io::Read;
                assert_eq!(ws.get_mut().read(&mut [0_u8; 1]).unwrap(), 0);
                return;
            }
            let ack = ws.read().unwrap().into_text().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&ack).unwrap(),
                json!({"envelope_id":event["envelope_id"]})
            );
        }
        ws.send(Message::Text(
            r#"{"type":"disconnect","reason":"refresh_requested"}"#.into(),
        ))
        .unwrap();
    });
    (
        reply(200, "", &json!({"ok":true,"url":url}).to_string()),
        worker,
    )
}

#[test]
fn receipt_follows_saved_offset_and_redelivery_keeps_the_message_key() {
    let (response, worker) = socket(vec![envelope("one"), envelope("two")]);
    let fake = Fake::new(vec![auth(), response]);
    let mut p = client(fake.origin());
    assert_eq!(p.origin(), "slack");
    assert_eq!(p.account(), "T1:U0BOT");
    let first = p.poll_at(Some(70), WAIT, NOW).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, 71);
    let m = first[0].message.as_ref().unwrap();
    assert_eq!(
        m.sender,
        Some(Sender {
            id: "U1".into(),
            bot: false
        })
    );
    assert_eq!(m.thread, THREAD);
    assert_eq!(m.text, "<@U0BOT> hello");
    assert_eq!(m.sent_at, NOW);
    assert!(!m.direct);
    assert_eq!(p.poll_at(Some(70), WAIT, NOW).unwrap(), first);
    let again = p.poll_at(Some(71), WAIT, NOW).unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, 72);
    assert_eq!(again[0].message, first[0].message);
    assert!(p.poll_at(Some(72), WAIT, NOW).unwrap().is_empty());
    worker.join().unwrap();
    let who = fake.recv();
    let open = fake.recv();
    assert!(
        who.starts_with("POST /api/auth.test ")
            && who.contains("Authorization: Bearer xoxb-fixture")
            && !who.contains("xapp-")
    );
    assert!(
        open.starts_with("POST /api/apps.connections.open ")
            && open.contains("Authorization: Bearer xapp-fixture")
            && !open.contains("xoxb-")
    );
}

#[test]
fn stale_wrong_team_app_or_author_and_bot_echo_do_not_start_work() {
    let mut bad = Vec::new();
    for (path, value) in [
        ("/payload/team_id", json!("T2")),
        ("/payload/api_app_id", json!("A2")),
        ("/payload/event/user", json!("U2")),
        ("/payload/event/user", json!("U0BOT")),
        ("/payload/event_time", json!(NOW - 301)),
        ("/payload/event/ts", json!("1800000900.000000")),
        ("/payload/event/channel", json!("C1:bad")),
    ] {
        let mut event = envelope(&bad.len().to_string());
        *event.pointer_mut(path).unwrap() = value;
        bad.push(event);
    }
    let mut bot = envelope("bot");
    bot["payload"]["event"]["bot_id"] = json!("B123");
    bad.push(bot);
    let mut chatter = envelope("not-addressed");
    chatter["payload"]["event"] = json!({"type":"message","channel":"C1","channel_type":"channel","user":"U1","ts":"1800000000.000200","text":"ordinary chatter"});
    bad.push(chatter);
    let count = bad.len();
    let (response, worker) = socket(bad);
    let fake = Fake::new(vec![auth(), response]);
    let mut p = client(fake.origin());
    for _ in 0..count {
        assert!(p.poll_at(None, WAIT, NOW).unwrap().is_empty());
    }
    worker.join().unwrap();
}

#[test]
fn expiration_and_disconnect_allow_a_fresh_connection() {
    let mut old = envelope("old");
    old["payload"]["event"]["ts"] = json!("1799999800.000200");
    let (first, left) = scripted_socket(vec![old], false, Duration::ZERO);
    let mut dm = envelope("fresh");
    dm["payload"]["event"] = json!({"type":"message","channel":"D1","channel_type":"im","user":"U1","ts":"1800000000.000300","text":"hello"});
    let (second, right) = socket(vec![dm]);
    let fake = Fake::new(vec![auth(), first, second]);
    let mut p = client(fake.origin());
    assert_eq!(p.poll_at(None, WAIT, NOW).unwrap().len(), 1);
    assert!(p.poll_at(None, WAIT, NOW + 101).unwrap().is_empty());
    left.join().unwrap();
    let update = p.poll_at(None, WAIT, NOW).unwrap();
    let m = update[0].message.as_ref().unwrap();
    assert!(m.direct);
    assert_eq!(m.thread, "T1:D1:D1:U0BOT");
    assert!(p.poll_at(Some(update[0].id), WAIT, NOW).unwrap().is_empty());
    right.join().unwrap();
}

#[test]
fn origin_and_identity_are_scoped_before_use() {
    for host in [
        "slack.com.example",
        "slack.com@evil.invalid",
        "slack.com:8443",
    ] {
        assert!(
            Slack::new(
                "xapp-fixture",
                "xoxb-fixture",
                "A1",
                "T1",
                "U0BOT",
                &["U1"],
                Origin::Provider(host)
            )
            .is_none()
        );
    }
    assert!(
        Slack::new(
            "xapp-fixture\r\nbad",
            "xoxb-fixture",
            "A1",
            "T1",
            "U0BOT",
            &["U1"],
            Origin::Loopback(1)
        )
        .is_none()
    );
    let fake = Fake::new(vec![reply(
        200,
        "",
        r#"{"ok":true,"team_id":"T2","user_id":"U0BOT"}"#,
    )]);
    assert_eq!(
        client(fake.origin()).poll(None, WAIT),
        Err(PollError::Unauthorized)
    );
    let fake = Fake::new(vec![
        auth(),
        reply(200, "", r#"{"ok":true,"url":"wss://else.invalid/link"}"#),
    ]);
    assert!(client(fake.origin()).poll(None, WAIT).is_err());
    assert_eq!(
        client(Origin::Loopback(1)).send("T2:C1:1800000000.000100:U0BOT", "hi"),
        Sent::Refused
    );
}

#[test]
fn accepted_reply_records_slack_timestamp() {
    let fake = Fake::new(vec![
        auth(),
        reply(
            200,
            "",
            r#"{"ok":true,"channel":"C1","ts":"1800000000.000999"}"#,
        ),
    ]);
    assert_eq!(
        client(fake.origin()).send(THREAD, "hi"),
        Sent::Accepted("C1:1800000000.000999".into())
    );
    fake.recv();
    let post = fake.recv();
    assert!(
        post.starts_with("POST /api/chat.postMessage ")
            && post.contains("Authorization: Bearer xoxb-fixture")
            && !post.contains("xapp-")
    );
    let body: Value = serde_json::from_str(post.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["channel"], "C1");
    assert_eq!(body["thread_ts"], "1800000000.000100");
    assert_eq!(body["text"], "hi");
}
#[test]
fn refused_reply_reports_known_reason_only() {
    let fake = Fake::new(vec![
        auth(),
        reply(200, "", r#"{"ok":false,"error":"not_in_channel"}"#),
    ]);
    let mut p = client(fake.origin());
    assert_eq!(p.send(THREAD, "hi"), Sent::Refused);
    assert_eq!(
        p.last_send(),
        Some(&SendDetail::ProviderCode("not_in_channel"))
    );
}
#[test]
fn unknown_after_cut_reply() {
    let fake = Fake::new(vec![auth(), None]);
    assert_eq!(client(fake.origin()).send(THREAD, "hi"), Sent::Unknown);
    fake.recv();
    assert!(fake.recv().starts_with("POST /api/chat.postMessage "));
}
#[test]
fn ambiguous_or_malformed_answer_cannot_trigger_retry() {
    let fake = Fake::new(vec![
        auth(),
        reply(503, "", r#"{"ok":false,"error":"ratelimited"}"#),
        reply(200, "", r#"{"ok":true,"channel":"C1","ts":"xoxb-fixture"}"#),
        reply(200, "", r#"{"ok":false,"error":"internal_error"}"#),
    ]);
    let mut p = client(fake.origin());
    for _ in 0..3 {
        assert_eq!(p.send(THREAD, "hi"), Sent::Unknown);
        assert!(p.last_send().is_none());
    }
}
#[test]
fn never_left_is_not_sent() {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = Origin::Loopback(closed.local_addr().unwrap().port());
    drop(closed);
    assert_eq!(client(origin).send(THREAD, "hi"), Sent::NotSent);
}
#[test]
fn throttled_open_and_reply_keep_retry_delay() {
    let limited = reply(429, "Retry-After: 17\r\n", "{}");
    let fake = Fake::new(vec![auth(), limited.clone(), limited]);
    let mut p = client(fake.origin());
    let retry = Duration::from_secs(17);
    assert_eq!(p.poll(None, WAIT), Err(PollError::RateLimited(retry)));
    assert_eq!(p.send(THREAD, "hi"), Sent::NotSent);
    assert_eq!(p.last_send(), Some(&SendDetail::RateLimited(retry)));
}

#[test]
fn direct_message_uses_its_channel_without_creating_a_thread() {
    // src/shared/connectors/slack-place.ts:40 and connector-opaque-slack-place.test.ts:290
    let fake = Fake::new(vec![
        auth(),
        reply(
            200,
            "",
            r#"{"ok":true,"channel":"D1","ts":"1800000000.000999"}"#,
        ),
    ]);
    assert_eq!(
        client(fake.origin()).send("T1:D1:D1:U0BOT", "hi"),
        Sent::Accepted("D1:1800000000.000999".into())
    );
    fake.recv();
    let post = fake.recv();
    let body: Value = serde_json::from_str(post.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["channel"], "D1");
    assert!(body.get("thread_ts").is_none());
}

#[test]
#[ignore = "20 loopback repetitions for the transport gate"]
fn repeat_socket_timing() {
    for _ in 0..20 {
        receipt_follows_saved_offset_and_redelivery_keeps_the_message_key();
        stale_wrong_team_app_or_author_and_bot_echo_do_not_start_work();
        expiration_and_disconnect_allow_a_fresh_connection();
        expired_envelope_with_fresh_message_is_not_replayed_or_acked();
        time_spent_waiting_counts_against_the_envelope_window();
        direct_message_uses_its_channel_without_creating_a_thread();
    }
}

#[test]
fn expired_envelope_with_fresh_message_is_not_replayed_or_acked() {
    let mut old = envelope("old-envelope");
    old["payload"]["event_time"] = json!(NOW - 200);
    let (first, worker) = scripted_socket(vec![old], false, Duration::ZERO);
    let fake = Fake::new(vec![auth(), first]);
    let mut p = client(fake.origin());
    assert_eq!(p.poll_at(None, WAIT, NOW).unwrap().len(), 1);
    assert!(p.poll_at(None, WAIT, NOW + 101).unwrap().is_empty());
    worker.join().unwrap();
}

#[test]
fn time_spent_waiting_counts_against_the_envelope_window() {
    let mut old = envelope("delayed");
    old["payload"]["event_time"] = json!(NOW - 300);
    let (first, worker) = scripted_socket(vec![old], true, Duration::from_millis(1050));
    let fake = Fake::new(vec![auth(), first]);
    let mut p = client(fake.origin());
    assert!(p.poll_at(None, WAIT, NOW).unwrap().is_empty());
    worker.join().unwrap();
}

#[test]
fn wrong_workspace_cannot_pass_setup_before_registration() {
    let fake=Fake::new(vec![reply(200,"",r#"{"ok":true,"team_id":"T2","user_id":"U0BOT"}"#)]);
    let mut p=client(fake.origin());
    assert!(matches!(p.verify_account(),Err(PollError::Unauthorized)));
    assert!(fake.recv().starts_with("POST /api/auth.test "));
}
