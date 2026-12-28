//! Guild and user IDs from Orca's bots-discord.test.ts. The relay's Gateway
//! peer is absent upstream, so the wire envelopes below are synthetic.
mod support;
use waing_bots_transport::{
    Origin, PollError, Provider, Sender, Sent,
    discord::{Discord, OFFICIAL},
    rest::SendDetail,
};
use serde_json::{Value, json};
use std::{
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};
use support::{Fake, reply};
use tungstenite::{Message, WebSocket, accept};

const BOT: &str = "300000000000000001";
const GUILD: &str = "100000000000000001";
const USER: &str = "200000000000000001";
const OTHER: &str = "200000000000000002";
const CHANNEL: &str = "400000000000000001";
const MESSAGE: &str = "500000000000000001";
const NOW: i64 = 1767225600;
const WAIT: Duration = Duration::from_secs(5);

fn client(origin: Origin) -> Discord {
    Discord::new("fixture", BOT, Some(GUILD), CHANNEL, &[USER], origin).unwrap()
}

#[test]
fn cursors_are_distinct_for_guild_dm_channel_and_new_installation() {
    let mut guild = client(OFFICIAL);
    let other = Discord::new("fixture",BOT,Some(OTHER),CHANNEL,&[USER],OFFICIAL).unwrap();
    let thread = Discord::new("fixture",BOT,Some(GUILD),MESSAGE,&[USER],OFFICIAL).unwrap();
    let dm = Discord::new("fixture",BOT,None,CHANNEL,&[USER],OFFICIAL).unwrap();
    let original = guild.installation().to_owned();
    assert!(!original.contains("fixture"));
    for route in [other,thread,dm] { assert_ne!(original,route.installation()); }
    assert!(guild.bind_revision(2));
    assert_ne!(original,guild.installation());
    assert!(!guild.bind_revision(3));
}

fn listener() -> (TcpListener, Fake) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    let http = Fake::new(vec![reply(200, "", &json!({"url":url}).to_string())]);
    (server, http)
}

type Peer = WebSocket<TcpStream>;
fn send(s: &mut Peer, v: Value) {
    s.send(Message::Text(v.to_string().into())).unwrap();
}
fn recv(s: &mut Peer) -> Value {
    serde_json::from_str(&s.read().unwrap().into_text().unwrap()).unwrap()
}
fn hello(server: &TcpListener, interval: u64) -> (Peer, Value) {
    let (stream, _) = server.accept().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut s = accept(stream).unwrap();
    send(&mut s, json!({"op":10,"d":{"heartbeat_interval":interval}}));
    let v = recv(&mut s);
    assert!(v["d"]["token"] == "fixture");
    (s, v)
}
fn ready(bot: &str) -> Value {
    json!({"op":0,"s":1,"t":"READY","d":{"user":{"id":bot,"bot":true},"session_id":"session-fixture"}})
}
fn message(seq: u64) -> Value {
    json!({"op":0,"s":seq,"t":"MESSAGE_CREATE","d":{"guild_id":GUILD,"channel_id":CHANNEL,"id":MESSAGE,"type":0,
        "author":{"id":USER,"username":"mchen"},"content":"hello","timestamp":"2026-01-01T00:00:00.000000+00:00"}})
}

#[test]
fn scoped_delivery_replay_heartbeat_and_gateway_resume() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, id) = hello(&server, 45000);
        assert_eq!(id["op"], 2);
        assert_eq!(id["d"]["intents"].as_u64().unwrap() & (1 << 9), 1 << 9);
        send(&mut s, ready(BOT));
        send(&mut s, message(2));
        send(&mut s, json!({"op":1,"d":null}));
        assert_eq!(recv(&mut s), json!({"op":1,"d":2}));
        send(&mut s, json!({"op":11,"d":null}));
        send(&mut s, json!({"op":7,"d":null}));
        let (mut s, resume) = hello(&server, 45000);
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["seq"], 2);
        assert!(resume["d"]["session_id"] == "session-fixture");
        send(&mut s, json!({"op":0,"t":"RESUMED","s":3,"d":{}}));
        send(&mut s, message(4));
    });
    let mut bot = client(http.origin());
    assert_eq!((bot.origin(), bot.account()), ("discord", BOT));
    let first = bot.poll_at(Some(234), WAIT, NOW).unwrap();
    let req = http.recv();
    assert!(req.starts_with("GET /api/v10/gateway/bot "));
    assert!(req.contains("Authorization: Bot fixture\r\n"));
    assert_eq!(first.len(), 1);
    let m = first[0].message.as_ref().unwrap();
    assert_eq!(
        m.sender,
        Some(Sender {
            id: USER.into(),
            bot: false
        })
    );
    assert_eq!(m.thread, CHANNEL);
    assert_eq!(m.text, "hello");
    assert_eq!(m.sent_at, NOW);
    assert!(!m.direct);
    assert!(first[0].id > 234);
    let saved = Some(first[0].id);
    assert!(bot.poll_at(saved, WAIT, NOW).unwrap().is_empty());
    let duplicate = bot.poll_at(saved, WAIT, NOW).unwrap();
    assert_eq!(duplicate.len(), 1);
    assert!(duplicate[0].id > first[0].id);
    assert_eq!(duplicate[0].message.as_ref().unwrap().event, m.event);
    peer.join().unwrap();
}

#[test]
fn gateway_removal_blocks_posts_to_that_installation() {
    let (server,http) = listener();
    let peer = thread::spawn(move || {
        let (mut s,identify) = hello(&server,45000);
        assert_eq!(identify["d"]["intents"].as_u64().unwrap() & 1,1);
        send(&mut s,ready(BOT));
        send(&mut s,json!({"op":0,"s":2,"t":"GUILD_DELETE","d":{"id":OTHER}}));
        send(&mut s,json!({"op":0,"s":3,"t":"GUILD_DELETE","d":{"id":GUILD}}));
    });
    let mut p = client(http.origin());
    assert_eq!(p.poll_at(None,WAIT,NOW),Err(PollError::Unauthorized));
    assert_eq!(p.send(CHANNEL,"blocked"),Sent::Refused);
    assert_eq!(p.poll_at(None,WAIT,NOW),Err(PollError::Unauthorized));
    peer.join().unwrap();
}

#[test]
fn automatic_heartbeat_and_missing_ack_disconnect() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 250);
        send(&mut s, ready(BOT));
        assert_eq!(recv(&mut s)["op"], 1);
        assert!(s.read().is_err());
    });
    assert_eq!(
        client(http.origin()).poll_at(None, WAIT, NOW),
        Err(PollError::Unavailable)
    );
    peer.join().unwrap();
}

#[test]
fn scope_freshness_and_human_author_are_required() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(BOT));
        for (i, (field, value)) in [
            ("guild_id", json!("100000000000000002")),
            ("channel_id", json!(OTHER)),
            ("author", json!({"id":OTHER})),
            ("author", json!({"id":USER,"bot":true})),
            ("webhook_id", json!(USER)),
            ("timestamp", json!("2025-12-31T23:54:59Z")),
            ("timestamp", json!("2026-01-01T00:05:01Z")),
            ("id", json!("not-a-snowflake")),
        ]
        .into_iter()
        .enumerate()
        {
            let mut event = message(i as u64 + 2);
            event["d"][field] = value;
            send(&mut s, event);
        }
        send(&mut s, json!({"op":7}));
    });
    assert!(
        client(http.origin())
            .poll_at(None, WAIT, NOW)
            .unwrap()
            .is_empty()
    );
    peer.join().unwrap();
}

#[test]
fn direct_message_requires_no_guild_and_expires_on_replay() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(BOT));
        send(&mut s, message(2));
        let mut direct = message(3);
        direct["d"].as_object_mut().unwrap().remove("guild_id");
        send(&mut s, direct);
    });
    let mut bot = Discord::new("fixture", BOT, None, CHANNEL, &[USER], http.origin()).unwrap();
    assert!(
        bot.poll_at(None, WAIT, NOW).unwrap()[0]
            .message
            .as_ref()
            .unwrap()
            .direct
    );
    assert!(bot.poll_at(None, WAIT, NOW + 301).unwrap().is_empty());
    peer.join().unwrap();
}

#[test]
fn mismatched_ready_identity_is_unauthorized() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(OTHER));
    });
    assert_eq!(
        client(http.origin()).poll_at(None, WAIT, NOW),
        Err(PollError::Unauthorized)
    );
    peer.join().unwrap();
}

#[test]
fn fixed_origins_and_snowflake_scope_only() {
    for bad in [
        "discord.com.evil",
        "discord.com@evil.invalid",
        "gateway.discord.gg",
    ] {
        assert!(
            Discord::new(
                "fixture",
                BOT,
                Some(GUILD),
                CHANNEL,
                &[USER],
                Origin::Provider(bad)
            )
            .is_none()
        );
    }
    assert!(Discord::new("fixture", BOT, Some("bad"), CHANNEL, &[USER], OFFICIAL).is_none());
    assert!(Discord::new("bad\r\nheader", BOT, None, CHANNEL, &[USER], OFFICIAL).is_none());
    assert!(Discord::new("fixture", BOT, None, CHANNEL, &["bad"], OFFICIAL).is_none());
    let fake = Fake::new(vec![reply(
        200,
        "",
        r#"{"url":"wss://gateway.discord.gg/"}"#,
    )]);
    assert_eq!(
        client(fake.origin()).poll(None, WAIT),
        Err(PollError::Unavailable)
    );
    assert_eq!(
        client(Origin::Loopback(1)).send(OTHER, "test"),
        Sent::Refused
    );
}

#[test]
fn accepted_message_receipt_and_mentions_disabled() {
    let fake = Fake::new(vec![reply(
        200,
        "",
        &json!({"id":MESSAGE,"channel_id":CHANNEL}).to_string(),
    )]);
    assert_eq!(
        client(fake.origin()).send(CHANNEL, "@everyone"),
        Sent::Accepted(MESSAGE.into())
    );
    let req = fake.recv();
    assert!(req.starts_with(&format!("POST /api/v10/channels/{CHANNEL}/messages ")));
    assert!(req.contains("Authorization: Bot fixture\r\n"));
    let body: Value = serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["content"], "@everyone");
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
}
#[test]
fn refused_reports_missing_permissions_without_raw_text() {
    let fake = Fake::new(vec![reply(
        403,
        "",
        r#"{"code":50013,"message":"fixture"}"#,
    )]);
    let mut p = client(fake.origin());
    assert_eq!(p.send(CHANNEL, "test"), Sent::Refused);
    assert_eq!(p.last_send(), Some(&SendDetail::ProviderCode("50013")));
    assert_eq!(Provider::last_send(&p),p.last_send());
}
#[test]
fn lost_answer_unknown() {
    let fake = Fake::new(vec![None]);
    assert_eq!(client(fake.origin()).send(CHANNEL, "test"), Sent::Unknown);
    assert!(fake.recv().contains("test"));
}
#[test]
fn never_left_not_sent() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    assert_eq!(
        client(Origin::Loopback(port)).send(CHANNEL, "test"),
        Sent::NotSent
    );
}
#[test]
fn rate_limit_reports_fractional_time_and_gateway_header() {
    let fake = Fake::new(vec![
        reply(429, "", r#"{"retry_after":1.25}"#),
        reply(429, "Retry-After: 8\r\n", "{}"),
    ]);
    let mut p = client(fake.origin());
    assert_eq!(p.send(CHANNEL, "test"), Sent::NotSent);
    assert_eq!(Provider::last_send(&p),p.last_send());
    assert_eq!(
        p.last_send(),
        Some(&SendDetail::RateLimited(Duration::from_millis(1250)))
    );
    assert_eq!(
        p.poll(None, WAIT),
        Err(PollError::RateLimited(Duration::from_secs(8)))
    );
}

#[test]
fn invalid_session_requires_a_new_identify_before_dispatch() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(BOT));
        send(&mut s, json!({"op":9,"d":false}));
        let (mut s, second) = hello(&server, 45000);
        assert_eq!(second["op"], 2);
        send(&mut s, message(2));
    });
    let mut bot = client(http.origin());
    assert_eq!(bot.poll_at(None, WAIT, NOW), Err(PollError::Unavailable));
    assert_eq!(bot.poll_at(None, WAIT, NOW), Err(PollError::Unavailable));
    peer.join().unwrap();
}

#[test]
fn malformed_or_oversize_gateway_payload_is_rejected() {
    for data in ["{".to_string(), " ".repeat((1 << 20) + 1)] {
        let (server, http) = listener();
        let peer = thread::spawn(move || {
            let (mut s, _) = hello(&server, 45000);
            send(&mut s, ready(BOT));
            let _ = s.send(Message::Text(data.into()));
        });
        assert_eq!(
            client(http.origin()).poll_at(None, WAIT, NOW),
            Err(PollError::Unavailable)
        );
        peer.join().unwrap();
    }
}

#[test]
fn incomplete_wrong_channel_and_gateway_error_are_unknown() {
    let fake = Fake::new(vec![
        reply(200, "", "{}"),
        reply(
            200,
            "",
            &json!({"id":MESSAGE,"channel_id":OTHER}).to_string(),
        ),
        reply(503, "", r#"{"retry_after":7}"#),
    ]);
    let mut provider = client(fake.origin());
    for _ in 0..3 {
        assert_eq!(provider.send(CHANNEL, "test"), Sent::Unknown);
        assert_eq!(provider.last_send(), None);
        fake.recv();
    }
}

#[test]
#[ignore = "20 loopback repetitions for the transport gate"]
fn repeat_socket_timing() {
    for _ in 0..20 {
        scoped_delivery_replay_heartbeat_and_gateway_resume();
        automatic_heartbeat_and_missing_ack_disconnect();
        scope_freshness_and_human_author_are_required();
        direct_message_requires_no_guild_and_expires_on_replay();
        mismatched_ready_identity_is_unauthorized();
        invalid_session_requires_a_new_identify_before_dispatch();
        malformed_or_oversize_gateway_payload_is_rejected();
        expired_pending_resumes_before_the_unsaved_dispatch();
        pending_replay_services_heartbeat_without_acking_dispatch();
        wait_time_counts_towards_expiry();
        gateway_close_codes_identify_or_stop();
    }
}

#[test]
fn expired_pending_resumes_before_the_unsaved_dispatch() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(BOT));
        send(&mut s, message(2));
        let (mut s, resume) = hello(&server, 45000);
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["seq"], 1);
        send(&mut s, json!({"op":7}));
    });
    let mut bot = client(http.origin());
    assert_eq!(bot.poll_at(None, WAIT, NOW).unwrap().len(), 1);
    assert!(bot.poll_at(None, WAIT, NOW + 301).unwrap().is_empty());
    assert!(bot.poll_at(None, WAIT, NOW + 301).unwrap().is_empty());
    peer.join().unwrap();
}

#[test]
fn pending_replay_services_heartbeat_without_acking_dispatch() {
    let (server, http) = listener();
    let (tx, rx) = std::sync::mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(BOT));
        send(&mut s, message(2));
        send(&mut s, json!({"op":1}));
        assert_eq!(recv(&mut s), json!({"op":1,"d":1}));
        send(&mut s, json!({"op":11}));
        tx.send(()).unwrap();
        let _ = s.read();
    });
    let mut bot = client(http.origin());
    let pending = bot.poll_at(None, WAIT, NOW).unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    while rx.try_recv().is_err() {
        assert!(std::time::Instant::now() < deadline);
        assert_eq!(bot.poll_at(None, WAIT, NOW).unwrap(), pending);
    }
    drop(bot);
    peer.join().unwrap();
}

#[test]
fn wait_time_counts_towards_expiry() {
    let (server, http) = listener();
    let peer = thread::spawn(move || {
        let (mut s, _) = hello(&server, 45000);
        send(&mut s, ready(BOT));
        thread::sleep(Duration::from_millis(1050));
        send(&mut s, message(2));
        send(&mut s, json!({"op":7}));
    });
    assert!(
        client(http.origin())
            .poll_at(None, WAIT, NOW + 300)
            .unwrap()
            .is_empty()
    );
    peer.join().unwrap();
}

#[test]
fn gateway_close_codes_identify_or_stop() {
    use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    for code in [4007u16, 4009, 4004] {
        let (server, http) = listener();
        let peer = thread::spawn(move || {
            let (mut s, _) = hello(&server, 45000);
            send(&mut s, ready(BOT));
            s.close(Some(CloseFrame {
                code: CloseCode::from(code),
                reason: "".into(),
            }))
            .unwrap();
            if code != 4004 {
                let (mut s, identify) = hello(&server, 45000);
                assert_eq!(identify["op"], 2);
                send(&mut s, json!({"op":7}));
            }
        });
        let mut bot = client(http.origin());
        if code == 4004 {
            assert_eq!(bot.poll_at(None, WAIT, NOW), Err(PollError::Unauthorized));
        } else {
            assert_eq!(bot.poll_at(None, WAIT, NOW), Err(PollError::Unavailable));
            assert!(bot.poll_at(None, WAIT, NOW).unwrap().is_empty());
        }
        peer.join().unwrap();
    }
}
