use waing_bots_transport::{Origin, PollError};
// Exercise the private wire client without exporting arbitrary network calls.
#[path = "../src/ws.rs"]
mod ws;
use std::{net::TcpListener, thread, time::Duration};
use tungstenite::{Message, accept};
use ws::{Frame, Socket};
const WAIT: Duration = Duration::from_secs(3);
#[test]
fn exact_authority_and_separate_loopback_only() {
    for url in [
        "wss://gateway.discord.gg.bad/",
        "ws://gateway.discord.gg/",
        "wss://gateway.discord.gg@else.invalid/",
        "wss://gateway.discord.gg:80/",
        "ws://127.0.0.1:1234/",
    ] {
        assert!(!ws::allowed_url(
            url,
            &Origin::Provider("discord.com"),
            &["gateway.discord.gg"]
        ));
    }
    assert!(ws::allowed_url(
        "wss://gateway.discord.gg/?v=10",
        &Origin::Provider("discord.com"),
        &["gateway.discord.gg"]
    ));
    for url in [
        "wss://gateway.discord.gg/",
        "ws://localhost:9/",
        "ws://127.0.0.1:12@x/",
        "ws://127.0.0.1:9/\r\nHost: x",
    ] {
        assert!(!ws::allowed_url(
            url,
            &Origin::Loopback(1),
            &["gateway.discord.gg"]
        ));
    }
}
#[test]
fn bounded_binary_ping_and_text() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/events", server.local_addr().unwrap());
    let t = thread::spawn(move || {
        let (stream, _) = server.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        let mut socket = accept(stream).unwrap();
        socket.send(Message::Ping(vec![1].into())).unwrap();
        socket.send(Message::Text("hello".into())).unwrap();
        assert!(socket.read().unwrap().is_pong());
        assert_eq!(socket.read().unwrap().into_data().as_ref(), b"abc");
        let _ = socket.send(Message::Binary(vec![0; (1 << 20) + 1].into()));
    });
    let mut s = Socket::connect(&url, &Origin::Loopback(1), &[]).unwrap();
    assert!(matches!(s.read(WAIT),Ok(Some(Frame::Text(t))) if t=="hello"));
    s.send(Frame::Binary(b"abc".to_vec())).unwrap();
    assert!(matches!(s.read(WAIT), Err(PollError::Unavailable)));
    // The client can reject the length header before the server finishes writing.
    drop(s);
    t.join().unwrap();
}

#[test]
fn credential_bearing_socket_traces_are_disabled() {
    assert_eq!(log::STATIC_MAX_LEVEL, log::LevelFilter::Info);
}

#[test]
#[ignore = "20 loopback repetitions for the transport gate"]
fn repeat_socket_timing() {
    for _ in 0..20 {
        bounded_binary_ping_and_text();
        only_the_numeric_close_code_survives();
    }
}

#[test]
fn only_the_numeric_close_code_survives() {
    use tungstenite::protocol::CloseFrame;
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/events", server.local_addr().unwrap());
    let t = thread::spawn(move || {
        let (stream, _) = server.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut socket = accept(stream).unwrap();
        socket
            .close(Some(CloseFrame {
                code: 4009.into(),
                reason: "fixture".into(),
            }))
            .unwrap();
    });
    let mut s = Socket::connect(&url, &Origin::Loopback(1), &[]).unwrap();
    assert_eq!(s.close_code(), None);
    assert!(matches!(s.read(WAIT), Err(PollError::Unavailable)));
    assert_eq!(s.close_code(), Some(4009));
    t.join().unwrap();
}
