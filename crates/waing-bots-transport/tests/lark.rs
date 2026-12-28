//! Loopback versions of Orca lark-ws-client.test.ts:43,79 and lark-rest-client.test.ts:103.
mod support;
use waing_bots_transport::{
    Origin, PollError, Provider, Sent,
    lark::{FEISHU, LARK, Lark},
    rest::{SendDetail, unix_time},
};
use serde_json::{Value, json};
use std::{net::TcpListener, thread, time::Duration};
use support::{Fake, reply};
use tungstenite::{Message, accept};
const WAIT: Duration = Duration::from_secs(5);
const APP: &str = "cli_a1b2c3d4e5f60099";
const ROOM: &str = "oc_1";

fn client(origin: Origin) -> Lark {
    Lark::new(APP, "fixture", "fake_tenant", &["ou_user"], origin).unwrap()
}
fn ok(value: Value) -> Option<String> {
    reply(200, "", &value.to_string())
}
fn auth() -> Option<String> {
    ok(json!({"code":0,"tenant_access_token":"tok_rl","expire":7200}))
}
fn event() -> Value {
    let at = (unix_time() * 1000).to_string();
    json!({"schema":"2.0","header":{"event_type":"im.message.receive_v1","event_id":"ev_1","app_id":APP,"tenant_key":"fake_tenant","create_time":at},
    "event":{"sender":{"sender_id":{"open_id":"ou_user"},"sender_type":"user","tenant_key":"fake_tenant"},
    "message":{"message_id":"om_multi_1","chat_type":"p2p","chat_id":ROOM,"create_time":at,"message_type":"text","content":"{\"text\":\"hello\"}"}}})
}

// Independent protobuf fixture. uint64 2^60+42 and 2^61+99, service 1.
const IDS: &[u8] = &[
    8, 170, 128, 128, 128, 128, 128, 128, 128, 16, 16, 227, 128, 128, 128, 128, 128, 128, 128, 32,
    24, 1, 32, 1,
];
const PING: &[u8] = b"\x08\0\x10\0\x18\x01\x20\0*\x0c\x0a\x04type\x12\x04ping";
fn frame(seq: u8, sum: u8, payload: &[u8]) -> Vec<u8> {
    let mut data = IDS.to_vec();
    data.extend_from_slice(b"*\x0d\x0a\x04type\x12\x05event*\x0f\x0a\x0amessage_id\x12\x01m");
    data.extend_from_slice(b"*\x08\x0a\x03sum\x12\x01");
    data.push(b'0' + sum);
    data.extend_from_slice(b"*\x08\x0a\x03seq\x12\x01");
    data.push(b'0' + seq);
    data.extend_from_slice(b"2\x04utf8:\x04jsonB");
    let mut n = payload.len();
    while n >= 128 {
        data.push(n as u8 | 128);
        n >>= 7;
    }
    data.push(n as u8);
    data.extend_from_slice(payload);
    data
}
fn discovery(server: &TcpListener) -> Option<String> {
    ok(
        json!({"code":0,"data":{"URL":format!("ws://{}/ws?service_id=1",server.local_addr().unwrap()),"ClientConfig":{"PingInterval":30}}}),
    )
}
#[test]
fn app_and_region_are_bound_before_discovery() {
    assert_eq!(client(LARK).account(), APP);
    assert_eq!(client(FEISHU).origin(), "lark");
    for origin in [
        Origin::Provider("open.feishu.cn.evil"),
        Origin::Provider("open.larksuite.com@other"),
    ] {
        assert!(Lark::new(APP, "fixture", "tenant", &["ou_user"], origin).is_none());
    }
    let fake = Fake::new(vec![
        ok(json!({"code":0,"data":{"URL":"ws://127.0.0.1:1@elsewhere.invalid/?service_id=1"}})),
        ok(json!({"code":1000040345})),
    ]);
    let mut c = client(fake.origin());
    assert_eq!(c.poll(None, WAIT), Err(PollError::Unavailable));
    assert_eq!(c.poll(None, WAIT), Err(PollError::Unauthorized));
}
#[test]
fn ping_reverse_fragments_ack_only_saved_cursor_and_stable_key() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fake = Fake::new(vec![discovery(&listener)]);
    let t = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut ws = accept(stream).unwrap();
        assert_eq!(&ws.read().unwrap().into_data()[..], PING);
        for bad in [
            vec![8, 128],
            vec![8, 1, 16, 2, 24, 1],
            vec![66, 255, 255, 255, 255, 255, 255, 255, 255, 255, 2],
            frame(0, 0, b"{}"),
            frame(1, 1, b"{}"),
        ] {
            ws.send(Message::Binary(bad.into())).unwrap();
        }
        for _ in 0..2 {
            let payload = event().to_string();
            let parts: Vec<_> = payload
                .as_bytes()
                .chunks(payload.len().div_ceil(3))
                .collect();
            for (seq, part) in parts.iter().enumerate().rev() {
                ws.send(Message::Binary(frame(seq as u8, 3, part).into()))
                    .unwrap();
            }
            let ack = ws.read().unwrap().into_data();
            assert!(ack.starts_with(IDS));
            assert!(ack.windows(6).any(|s| s == b"biz_rt"));
            assert!(ack.ends_with(br#"{"code":200}"#));
        }
    });
    let mut c = client(fake.origin());
    let first = c.poll(Some(41), WAIT).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, 42);
    let m = first[0].message.as_ref().unwrap();
    assert_eq!(
        (&*m.thread, &*m.event, &*m.text),
        (ROOM, "om_multi_1", "hello")
    );
    assert!(m.direct);
    assert_eq!(m.sender.as_ref().unwrap().id, "ou_user");
    let req = fake.recv();
    assert!(req.starts_with("POST /callback/ws/endpoint "));
    assert!(req.to_ascii_lowercase().contains("locale: zh\r\n"));
    let creds: Value = serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(creds["AppID"], APP);
    assert_eq!(c.poll(Some(41), Duration::ZERO).unwrap(), first);
    let next = c.poll(Some(42), WAIT).unwrap();
    assert_eq!(next[0].id, 43);
    assert_eq!(next[0].message.as_ref().unwrap().event, m.event);
    c.poll(Some(43), Duration::ZERO).unwrap();
    t.join().unwrap();
}
#[test]
fn stale_malformed_and_unauthorized_give_no_update() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fake = Fake::new(vec![discovery(&listener)]);
    let t = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut ws = accept(stream).unwrap();
        ws.read().unwrap();
        for (path, value) in [
            ("/header/app_id", "other"),
            ("/header/tenant_key", "other"),
            ("/event/sender/sender_id/open_id", "ou_other"),
            ("/event/sender/sender_type", "app"),
            ("/event/message/create_time", "1000"),
            ("/header/create_time", "1000"),
            ("/event/message/content", "{"),
        ] {
            let mut body = event();
            *body.pointer_mut(path).unwrap() = json!(value);
            ws.send(Message::Binary(
                frame(0, 1, body.to_string().as_bytes()).into(),
            ))
            .unwrap();
            let ack = ws.read().unwrap().into_data();
            assert!(ack.ends_with(br#"{"code":200}"#));
        }
        ws.close(None).unwrap();
    });
    let mut c = client(fake.origin());
    assert_eq!(c.poll(None, WAIT), Err(PollError::Unavailable));
    t.join().unwrap();
}
#[test]
fn accepted_once_with_delivery_uuid() {
    let fake = Fake::new(vec![
        auth(),
        ok(json!({"code":0,"data":{"message_id":"om_sent_1","chat_id":ROOM}})),
    ]);
    let mut c = client(fake.origin());
    assert_eq!(
        c.send_with_uuid(ROOM, "hello", "idemp-key-1"),
        Sent::Accepted("om_sent_1".into())
    );
    assert!(
        fake.recv()
            .starts_with("POST /open-apis/auth/v3/tenant_access_token/internal ")
    );
    let req = fake.recv();
    assert!(req.starts_with("POST /open-apis/im/v1/messages?receive_id_type=chat_id "));
    assert!(req.contains("Authorization: Bearer tok_rl\r\n"));
    let body: Value = serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        body,
        json!({"receive_id":ROOM,"msg_type":"text","content":"{\"text\":\"hello\"}","uuid":"idemp-key-1"})
    );
}
#[test]
fn refused_permission_does_not_echo_reason_text() {
    let fake = Fake::new(vec![
        auth(),
        ok(json!({"code":230027,"msg":"do not echo fixture"})),
    ]);
    let mut c = client(fake.origin());
    assert_eq!(c.send(ROOM, "hello"), Sent::Refused);
    assert_eq!(c.last_send(), Some(&SendDetail::ProviderCode("230027")));
}
#[test]
fn cut_after_post_is_unknown() {
    let fake = Fake::new(vec![auth(), None]);
    assert_eq!(client(fake.origin()).send(ROOM, "hello"), Sent::Unknown);
    fake.recv();
    assert!(fake.recv().contains("/open-apis/im/v1/messages"));
}
#[test]
fn closed_before_send() {
    let s = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = s.local_addr().unwrap().port();
    drop(s);
    assert_eq!(
        client(Origin::Loopback(port)).send(ROOM, "hello"),
        Sent::NotSent
    );
}
#[test]
fn ogw_reset_is_returned_without_retry() {
    let limit = reply(429, "x-ogw-ratelimit-reset: 2\r\n", r#"{"code":99991400}"#);
    let fake = Fake::new(vec![limit.clone(), auth(), limit]);
    let mut c = client(fake.origin());
    let delay = Duration::from_secs(2);
    assert_eq!(c.poll(None, WAIT), Err(PollError::RateLimited(delay)));
    assert_eq!(c.send(ROOM, "hello"), Sent::NotSent);
    assert_eq!(c.last_send(), Some(&SendDetail::RateLimited(delay)));
}

#[test]
fn ambiguous_or_mismatched_reply_is_unknown() {
    for answer in [
        ok(json!({"code":0,"data":{"message_id":"om_sent","chat_id":"other"}})),
        ok(json!({"code":0,"data":{"message_id":"fixture"}})),
        reply(503, "", r#"{"code":99991400}"#),
        ok(json!({"code":0,"data":{}})),
    ] {
        let fake = Fake::new(vec![auth(), answer]);
        assert_eq!(client(fake.origin()).send(ROOM, "hello"), Sent::Unknown);
    }
}
#[test]
fn group_message_targets_the_bound_root() {
    let fake = Fake::new(vec![
        auth(),
        ok(json!({"code":0,"data":{"message_id":"om_sent"}})),
    ]);
    let mut c = client(fake.origin());
    assert_eq!(c.send("oc_1/../evil", "oops"), Sent::Refused);
    assert_eq!(
        c.send("oc_1/om_root", "reply"),
        Sent::Accepted("om_sent".into())
    );
    fake.recv();
    let req = fake.recv();
    assert!(req.starts_with("POST /open-apis/im/v1/messages/om_root/reply "));
    let body: Value = serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["reply_in_thread"], true);
    assert_eq!(body["uuid"].as_str().unwrap().len(), 36);
}

#[test]
fn pong_changes_ping_period_and_close_causes_rediscovery() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fake = Fake::new(vec![discovery(&listener), discovery(&listener)]);
    let t = thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut socket = accept(stream).unwrap();
            assert_eq!(&socket.read().unwrap().into_data()[..], PING);
            let mut pong = PING.to_vec();
            let end = pong.len();
            pong[end - 3] = b'o';
            let config = br#"{"PingInterval":0.04}"#;
            pong.extend_from_slice(&[66, config.len() as u8]);
            pong.extend_from_slice(config);
            socket.send(Message::Binary(pong.into())).unwrap();
            assert_eq!(&socket.read().unwrap().into_data()[..], PING);
            socket.close(None).unwrap();
        }
    });
    let mut c = client(fake.origin());
    for _ in 0..2 {
        assert_eq!(c.poll(None, WAIT), Err(PollError::Unavailable));
        assert!(fake.recv().starts_with("POST /callback/ws/endpoint "));
    }
    t.join().unwrap();
}

#[test]
fn oversized_fragmented_payload_cannot_dispatch() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fake = Fake::new(vec![discovery(&listener)]);
    let t = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut socket = accept(stream).unwrap();
        assert_eq!(&socket.read().unwrap().into_data()[..], PING);
        let mut payload = event().to_string().into_bytes();
        payload.resize((1 << 20) + 2, b' ');
        for (i, chunk) in payload.chunks((1 << 19) + 1).enumerate() {
            socket
                .send(Message::Binary(frame(i as u8, 2, chunk).into()))
                .unwrap();
        }
        socket.close(None).unwrap();
    });
    assert_eq!(
        client(fake.origin()).poll(None, WAIT),
        Err(PollError::Unavailable)
    );
    t.join().unwrap();
}

#[test]
#[ignore = "20 loopback repetitions for the transport gate"]
fn repeat_socket_timing() {
    for _ in 0..20 {
        ping_reverse_fragments_ack_only_saved_cursor_and_stable_key();
        stale_malformed_and_unauthorized_give_no_update();
        group_message_targets_the_bound_root();
        pong_changes_ping_period_and_close_causes_rediscovery();
        oversized_fragmented_payload_cannot_dispatch();
        pending_checks_both_clocks_and_pings_until_saved();
        expired_unsaved_event_does_not_block_rediscovery();
        delayed_frame_crossing_the_window_is_ignored();
    }
}

#[test]
fn auth_throttle_stops_before_message_post() {
    let fake = Fake::new(vec![
        reply(200, "x-ogw-ratelimit-reset: 9\r\n", r#"{"code":99991400}"#),
        auth(),
        ok(json!({"code":0,"data":{"message_id":"om_2"}})),
    ]);
    let mut c = client(fake.origin());
    assert_eq!(c.send(ROOM, "first"), Sent::NotSent);
    assert_eq!(
        c.last_send(),
        Some(&SendDetail::RateLimited(Duration::from_secs(9)))
    );
    assert_eq!(c.send(ROOM, "second"), Sent::Accepted("om_2".into()));
    for _ in 0..2 {
        assert!(fake.recv().starts_with("POST /open-apis/auth/"));
    }
    assert!(fake.recv().contains("second"));
}

#[test]
fn malformed_group_root_cannot_become_a_top_level_message() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fake = Fake::new(vec![discovery(&listener)]);
    let t = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut socket = accept(stream).unwrap();
        socket.read().unwrap();
        for root in [json!(42), json!(null), json!("om_valid")] {
            let mut body = event();
            body["event"]["message"]["chat_type"] = json!("group");
            body["event"]["message"]["root_id"] = root;
            socket
                .send(Message::Binary(
                    frame(0, 1, body.to_string().as_bytes()).into(),
                ))
                .unwrap();
            assert!(
                socket
                    .read()
                    .unwrap()
                    .into_data()
                    .ends_with(br#"{"code":200}"#)
            );
        }
    });
    let mut c = client(fake.origin());
    let updates = c.poll(None, WAIT).unwrap();
    assert_eq!(updates[0].message.as_ref().unwrap().thread, "oc_1/om_valid");
    c.poll(Some(updates[0].id), Duration::ZERO).unwrap();
    t.join().unwrap();
}

#[test]
fn pending_checks_both_clocks_and_pings_until_saved() {
    use std::sync::mpsc;
    for path in ["/header/create_time", "/event/message/create_time"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Fake::new(vec![ok(
            json!({"code":0,"data":{"URL":format!("ws://{}/ws?service_id=1",listener.local_addr().unwrap()),"ClientConfig":{"PingInterval":0.02}}}),
        )]);
        let now = unix_time();
        let (tx, rx) = mpsc::channel();
        let t = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut socket = accept(stream).unwrap();
            assert_eq!(&socket.read().unwrap().into_data()[..], PING);
            let mut body = event();
            *body.pointer_mut(path).unwrap() = json!(((now - 299) * 1000).to_string());
            socket
                .send(Message::Binary(
                    frame(0, 1, body.to_string().as_bytes()).into(),
                ))
                .unwrap();
            for _ in 0..2 {
                assert_eq!(&socket.read().unwrap().into_data()[..], PING);
                tx.send(()).unwrap();
            }
            // A slow scheduler may allow extra pings during the first poll.
            loop {
                let frame = socket.read().unwrap().into_data();
                if &frame[..] != PING {
                    assert!(frame.ends_with(br#"{"code":200}"#));
                    break;
                }
            }
        });
        let mut c = client(fake.origin());
        let updates = c.poll_at(None, WAIT, now).unwrap();
        assert_eq!(updates.len(), 1);
        for _ in 0..2 {
            thread::sleep(Duration::from_millis(30));
            assert_eq!(c.poll_at(None, Duration::ZERO, now).unwrap(), updates);
            rx.recv_timeout(WAIT).unwrap();
        }
        c.poll_at(Some(updates[0].id), Duration::ZERO, now + 2)
            .unwrap();
        t.join().unwrap();
    }
}

#[test]
fn expired_unsaved_event_does_not_block_rediscovery() {
    for path in ["/header/create_time", "/event/message/create_time"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Fake::new(vec![discovery(&listener), discovery(&listener)]);
        let now = unix_time();
        let worker = thread::spawn(move || {
            for i in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                let mut ws = accept(stream).unwrap();
                assert_eq!(&ws.read().unwrap().into_data()[..], PING);
                let mut body = event();
                if i == 0 {
                    *body.pointer_mut(path).unwrap() = json!(((now - 299) * 1000).to_string());
                } else {
                    body["event"]["message"]["message_id"] = json!("om_fresh");
                }
                ws.send(Message::Binary(
                    frame(0, 1, body.to_string().as_bytes()).into(),
                ))
                .unwrap();
                if i == 0 {
                    assert!(ws.read().is_err());
                } else {
                    assert!(ws.read().unwrap().into_data().ends_with(br#"{"code":200}"#));
                }
            }
        });
        let mut c = client(fake.origin());
        assert_eq!(c.poll_at(None, WAIT, now).unwrap().len(), 1);
        assert!(c.poll_at(None, Duration::ZERO, now + 2).unwrap().is_empty());
        let next = c.poll_at(None, WAIT, now + 2).unwrap();
        assert_eq!(next[0].message.as_ref().unwrap().event, "om_fresh");
        c.poll_at(Some(next[0].id), Duration::ZERO, now + 2)
            .unwrap();
        worker.join().unwrap();
    }
}

#[test]
fn delayed_frame_crossing_the_window_is_ignored() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fake = Fake::new(vec![discovery(&listener)]);
    let now = unix_time();
    let worker = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut ws = accept(stream).unwrap();
        ws.read().unwrap();
        thread::sleep(Duration::from_millis(1050));
        for old in [true, false] {
            let mut body = event();
            if old {
                body["header"]["create_time"] = json!(((now - 300) * 1000).to_string());
            } else {
                body["event"]["message"]["message_id"] = json!("om_fresh");
            }
            ws.send(Message::Binary(
                frame(0, 1, body.to_string().as_bytes()).into(),
            ))
            .unwrap();
            ws.read().unwrap();
        }
    });
    let mut c = client(fake.origin());
    let next = c.poll_at(None, WAIT, now).unwrap();
    assert_eq!(next[0].message.as_ref().unwrap().event, "om_fresh");
    c.poll_at(Some(next[0].id), Duration::ZERO, now + 2)
        .unwrap();
    worker.join().unwrap();
}
