#![cfg(any(target_os = "macos", target_os = "linux"))]
//! The packaged host binary (`waing-bots-host telegram <root>`) against a fake
//! Telegram long poll and a fake OpenAI Responses server, both on loopback. Each turn
//! is a real SDK turn; the fakes count every model request and every posted message.
#[path = "support/fake_telegram.rs"]
mod fake_telegram;
use waing_bots_host::turns::Audience::Owner;
use fake_telegram::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PERSON: i64 = 42;
const LIMIT: Duration = Duration::from_secs(20);

/// Counts Responses requests and answers each with "hi 🌷".
fn fake_model() -> (u16, Arc<AtomicUsize>) {
    observing_model(|_| {})
}

fn observing_model(
    mut observe: impl FnMut(serde_json::Value) + Send + 'static,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let turns = Arc::new(AtomicUsize::new(0));
    let counted = turns.clone();
    std::thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    break;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; len];
            socket.read_exact(&mut body).unwrap();
            observe(serde_json::from_slice(&body).unwrap());
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for event in [
                json!({"type":"response.created","response":{"id":"resp_x"}}),
                json!({"type":"response.output_text.delta","delta":"hi 🌷"}),
                json!({"type":"response.completed","response":{"id":"resp_x","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi 🌷"}]}],"usage":{"input_tokens":7,"output_tokens":3}}}),
            ] {
                let _ = write!(socket, "data: {event}\n\n");
            }
        }
    });
    (port, turns)
}
fn profile() -> tempfile::TempDir {
    let d = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = waing_bots_host::open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    d
}
fn configure(root: &Path, telegram: serde_json::Value, model_port: u16) {
    let config = json!({
        "telegram": telegram,
        "model": {"name": "gpt-5.4", "loopback": model_port},
        "room": "room", "bot": "b", "host": "machine", "device": "d",
        "people": {PERSON.to_string(): "p"},
        "poll_seconds": 1
    });
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(root.join("telegram.json"))
        .unwrap();
    file.write_all(config.to_string().as_bytes()).unwrap();
}
fn start(root: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_waing-bots-host"))
        .arg("telegram")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}
fn stop(mut child: Child) -> String {
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}
fn polls_after(fake: &Fake, n: usize) {
    let seen = fake.count("getUpdates");
    assert!(fake.wait_for(
        LIMIT,
        |s| s.calls.iter().filter(|c| c.0 == "getUpdates").count() >= seen + n
    ));
}
fn status(root: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_waing-bots-host"))
        .arg("telegram-status")
        .arg(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn hello(update: i64, message: i64) -> serde_json::Value {
    let date = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    dm(update, message, PERSON, "hello", date)
}

#[test]
fn packaged_host_one_message_one_turn_one_reply_and_no_second_turn() {
    let d = profile();
    let fake = Fake::start();
    let (model, turns) = fake_model();
    configure(
        d.path(),
        json!({"token": TOKEN, "loopback": fake.port}),
        model,
    );
    let host = start(d.path());
    // A replay keeps the original send time even across a clock tick.
    let original = hello(100, 1);
    fake.push(original.clone());
    assert!(fake.wait_for(LIMIT, |s| !s.posted.is_empty()));
    polls_after(&fake, 2);
    // A duplicate: the same update offered again, and the same message under a new id.
    fake.with(|s| s.replay = vec![original.clone()]);
    let mut redelivery = original;
    redelivery["update_id"] = serde_json::json!(101);
    fake.push(redelivery);
    polls_after(&fake, 3);
    let log = stop(host);
    assert_eq!(turns.load(Ordering::SeqCst), 1);
    assert_eq!(fake.posted(), [(PERSON, "hi 🌷".into())]);
    // A restart offers nothing again.
    let host = start(d.path());
    polls_after(&fake, 2);
    let log = log + &stop(host);
    assert_eq!(turns.load(Ordering::SeqCst), 1);
    assert_eq!(fake.posted().len(), 1);
    assert_eq!(
        status(d.path()),
        "{\"event\":\"42:1\",\"reply\":\"delivered\"}\n"
    );
    assert!(!log.contains("fake-token") && !status(d.path()).contains("fake-token"));
}
#[test]
fn packaged_host_killed_between_send_and_ack_reads_unknown_and_never_resends() {
    let d = profile();
    let fake = Fake::start();
    let (model, turns) = fake_model();
    configure(
        d.path(),
        json!({"token": TOKEN, "loopback": fake.port}),
        model,
    );
    let pid = Arc::new(AtomicU32::new(0));
    let target = pid.clone();
    // Telegram posts the message; the host dies before it reads the answer.
    fake.with(|s| {
        s.after_post = Some(Box::new(move || {
            let pid = target.swap(0, Ordering::SeqCst);
            if pid != 0 {
                // SAFETY: signals a child this test started and still owns.
                unsafe { nix::libc::kill(pid as i32, nix::libc::SIGKILL) };
                std::thread::sleep(Duration::from_millis(300));
            }
        }))
    });
    let host = start(d.path());
    pid.store(host.id(), Ordering::SeqCst);
    // A replay keeps the original send time even across a clock tick.
    let original = hello(100, 1);
    fake.push(original.clone());
    assert!(fake.wait_for(LIMIT, |s| !s.posted.is_empty()));
    let out = host.wait_with_output().unwrap();
    assert!(!out.status.success(), "the host was killed");
    let host = start(d.path());
    fake.with(|s| s.replay = vec![original]);
    polls_after(&fake, 3);
    stop(host);
    assert_eq!(turns.load(Ordering::SeqCst), 1);
    assert_eq!(fake.posted().len(), 1);
    assert_eq!(
        status(d.path()),
        "{\"event\":\"42:1\",\"reply\":\"unknown\"}\n"
    );
}
/// The only signature long polling has is the server's certificate. A server on the
/// provider's TLS origin that cannot present a trusted one learns nothing.
#[test]
fn packaged_host_refuses_an_unsigned_server_and_starts_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut first = vec![0; 512];
        let n = socket.read(&mut first).unwrap_or(0);
        first.truncate(n);
        let body = json!({"ok": true, "result": [hello(100, 1)]}).to_string();
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        first
    });
    let d = profile();
    let (model, turns) = fake_model();
    configure(
        d.path(),
        json!({"token": TOKEN, "loopback_tls": port}),
        model,
    );
    let host = start(d.path());
    let first = seen.join().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    stop(host);
    assert_eq!(first.first(), Some(&0x16), "a TLS handshake record");
    assert!(!String::from_utf8_lossy(&first).contains("fake-token"));
    assert_eq!(turns.load(Ordering::SeqCst), 0);
    assert_eq!(status(d.path()), "");
}
#[test]
fn packaged_host_with_a_refused_token_stops_and_starts_nothing() {
    let d = profile();
    let fake = Fake::start();
    let (model, turns) = fake_model();
    let wrong = "4242:another-token-0123456789abcdef";
    configure(
        d.path(),
        json!({"token": wrong, "loopback": fake.port}),
        model,
    );
    fake.push(hello(100, 1));
    let out = start(d.path()).wait_with_output().unwrap();
    assert!(!out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stderr), "unauthorized\n");
    assert_eq!(turns.load(Ordering::SeqCst), 0);
    assert!(fake.posted().is_empty());
}

#[test]
fn personal_bot_keeps_followups_in_their_original_telegram_chat() {
    let d = profile();
    let fake = Fake::start();
    let (tx, rx) = std::sync::mpsc::channel();
    let (model, _) = observing_model(move |body| tx.send(body["input"].to_string()).unwrap());
    configure(d.path(), json!({"token":TOKEN,"loopback":fake.port}), model);
    let path = d.path().join("telegram.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["people"][(PERSON + 1).to_string()] = json!("p");
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    let host = start(d.path());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // Wait for each reply so same-thread sends cannot be batched.
    let mut inputs = Vec::new();
    for update in [
        dm(101, 1, PERSON, "orchard notes", now),
        dm(102, 1, PERSON + 1, "garden notes", now),
        dm(103, 2, PERSON, "orchard followup", now),
    ] {
        fake.push(update);
        if !fake.wait_for(LIMIT, |s| s.posted.len() > inputs.len()) {
            break;
        }
        if let Ok(input) = rx.try_recv() {
            inputs.push(input);
        }
    }
    stop(host);
    assert_eq!(inputs.len(), 3);
    assert!(inputs[0].contains("orchard notes"));
    assert!(inputs[1].contains("garden notes"));
    assert!(!inputs[1].contains("orchard notes"));
    assert!(inputs[2].contains("orchard followup"));
    assert!(inputs[2].contains("orchard notes"));
    assert!(!inputs[2].contains("garden notes"));
}

#[test]
fn manual_event_context_reaches_core_only_in_the_requested_turn() {
    use waing_bots_host::{
        bridge::{Binding, Bridge, Scheduled},
        schedules::Event,
        telegram_host::OpenAiAgent,
    };
    use waing_bots_transport::{Origin, telegram::Telegram};
    use waing_host::openai::OpenAi;
    let root = profile();
    let host = waing_bots_host::open(root.path()).unwrap();
    let fake = Fake::start();
    let (tx, rx) = std::sync::mpsc::channel();
    let (port, _) = observing_model(move |body| tx.send(body["input"].to_string()).unwrap());
    let mut agent = OpenAiAgent::new(OpenAi::loopback("gpt-5.4", port).unwrap()).unwrap();
    let now = 1797552000000;
    let mut bridge = Bridge::new(
        host.clone(),
        Telegram::new(TOKEN, Origin::Loopback(fake.port)).unwrap(),
        Binding {
            room: "room".into(),
            bot: "b".into(),
            host: "machine".into(),
            device: "d".into(),
            people: vec![(PERSON.to_string(), "p".into())],
        },
        vec![Scheduled {
            id: "notes".into(),
            schedule: "0 1 * * *".into(),
            zone: Some("UTC".into()),
            grace: 3600000,
            prompt: "Review notes".into(),
            thread: PERSON.to_string(),
        }],
        now,
    )
    .unwrap();
    for (index, text) in ["orchard", "garden"].into_iter().enumerate() {
        let at = now + index as i64;
        host.admit_event(
            Event {
                rule: "notes",
                key: text,
                subject: None,
                at,
            },
            at,
        )
        .unwrap();
        let (id, result) = bridge
            .run_now_with_event(&mut agent, "notes", text, at, |_, event| {
                Some(format!("{} event", event.key))
            })
            .unwrap();
        assert_eq!(result.as_deref(), Some("hi 🌷"));
        assert!(host.scheduled_reply(id).unwrap().is_none());
        let input = rx.recv_timeout(LIMIT).unwrap();
        assert!(input.contains("Review notes"));
        assert!(input.contains(&format!("{text} event")));
        if index == 1 {
            assert!(!input.contains("orchard event"));
        }
    }
    assert!(fake.posted().is_empty());
}

#[test]
fn one_admitted_operation_cannot_run_the_model_twice_or_change_its_prompt() {
    use waing_bots_host::{
        bridge::{Agent, Ask},
        telegram_host::OpenAiAgent,
    };
    use waing_core::{OperationId, SessionId};
    use waing_host::openai::OpenAi;
    let (port, calls) = fake_model();
    let mut agent = OpenAiAgent::new(OpenAi::loopback("gpt-5.4", port).unwrap()).unwrap();
    let id = SessionId::new("personal").unwrap();
    let mut turn = |op: &str, text: &str| {
        let ask = Ask {
            room: "room",
            person: Some("p"),
            rule: None,
            text,
        };
        agent.answer_operation(&ask, &id, OperationId::new(op).unwrap())
    };
    assert_eq!(turn("one", "hello").as_deref(), Some("hi 🌷"));
    assert_eq!(turn("one", "hello").as_deref(), Some("hi 🌷"));
    assert_eq!(turn("one", "different"), None);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(turn("two", "hello").as_deref(), Some("hi 🌷"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn personal_history_survives_host_restart_only_under_the_original_grant() {
    let d = profile();
    let fake = Fake::start();
    let (tx, rx) = std::sync::mpsc::channel();
    let (model, calls) = observing_model(move |body| tx.send(body["input"].to_string()).unwrap());
    configure(d.path(), json!({"token":TOKEN,"loopback":fake.port}), model);
    let mut inputs = Vec::new();
    for (i, text) in ["orchard notes", "orchard followup", "new membership"]
        .iter()
        .enumerate()
    {
        if i == 2 {
            let h = waing_bots_host::open(d.path()).unwrap();
            h.membership("room", &Owner, "p", false, 3).unwrap();
            h.membership("room", &Owner, "p", true, 4).unwrap();
        }
        let host = start(d.path());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        fake.push(dm(101 + i as i64, 1 + i as i64, PERSON, text, now));
        let answered = fake.wait_for(LIMIT, |s| s.posted.len() > i);
        if answered {
            polls_after(&fake, 1);
        }
        let log = stop(host);
        assert!(answered, "{log}");
        inputs.push(rx.recv_timeout(LIMIT).unwrap());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(inputs[1].contains("orchard followup"));
    assert_eq!(inputs[1].matches("orchard notes").count(), 1);
    assert!(inputs[1].contains("hi 🌷"));
    assert!(inputs[2].contains("new membership"));
    assert!(!inputs[2].contains("orchard"));
    assert!(!inputs[2].contains("hi 🌷"));
}

#[test]
fn missing_or_broken_personal_journal_does_not_start_a_fresh_conversation() {
    let d = profile();
    let fake = Fake::start();
    let (model, calls) = fake_model();
    configure(d.path(), json!({"token":TOKEN,"loopback":fake.port}), model);
    let host = start(d.path());
    fake.push(hello(100, 1));
    let posted = fake.wait_for(LIMIT, |s| !s.posted.is_empty());
    stop(host);
    assert!(posted);
    let db = d.path().join("bots/sdk.sqlite3");
    let original = db.with_extension("saved");
    assert_eq!(db.metadata().unwrap().permissions().mode() & 0o077, 0);
    std::fs::rename(&db, &original).unwrap();
    let before = fake.count("getUpdates");
    let refuses = || {
        let mut child = start(d.path());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = child.try_wait().unwrap();
        stop(child);
        assert!(status.is_some_and(|s| !s.success()));
        assert_eq!(fake.count("getUpdates"), before);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    };
    refuses();
    assert!(!db.exists());
    std::os::unix::fs::symlink(&original, &db).unwrap();
    refuses();
    std::fs::remove_file(&db).unwrap();
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&db)
        .unwrap();
    refuses();
    assert_eq!(db.metadata().unwrap().len(), 0);
    std::fs::remove_file(&db).unwrap();
    std::fs::rename(original, &db).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("DELETE FROM checkpoint", [])
        .unwrap();
    refuses();
}

#[test]
fn stale_valid_core_checkpoint_cannot_reset_an_acknowledged_conversation() {
    let d = profile();
    let fake = Fake::start();
    let (model, calls) = fake_model();
    configure(d.path(), json!({"token":TOKEN,"loopback":fake.port}), model);
    let db = d.path().join("bots/sdk.sqlite3");
    let host = start(d.path());
    polls_after(&fake, 1);
    stop(host);
    let initial = std::fs::read(&db).unwrap();
    let host = start(d.path());
    fake.push(hello(100, 1));
    assert!(fake.wait_for(LIMIT, |s| !s.posted.is_empty()));
    polls_after(&fake, 1);
    stop(host);
    let current = std::fs::read(&db).unwrap();
    assert_ne!(initial, current);
    std::fs::write(&db, initial).unwrap();
    let before = fake.count("getUpdates");
    let mut child = start(d.path());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none()
        && fake.count("getUpdates") == before
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.try_wait().unwrap();
    stop(child);
    assert_eq!(fake.count("getUpdates"), before);
    assert!(status.is_some_and(|s| !s.success()));
    std::fs::write(&db, current).unwrap();
    let host = start(d.path());
    polls_after(&fake, 1);
    stop(host);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn interrupted_checkpoint_accepts_either_side_once_then_reseals_the_observed_head() {
    for committed in [false, true] {
        let d = profile();
        let fake = Fake::start();
        let (model, calls) = fake_model();
        configure(d.path(), json!({"token":TOKEN,"loopback":fake.port}), model);
        let host = start(d.path());
        polls_after(&fake, 1);
        stop(host);
        let db = d.path().join("bots/bots.sqlite3");
        let open = || rusqlite::Connection::open(&db).unwrap();
        let digest: Vec<u8> = open()
            .query_row("SELECT digest FROM connector_core", [], |row| row.get(0))
            .unwrap();
        let other = vec![42u8; 32];
        let pair = if committed {
            (&other, &digest)
        } else {
            (&digest, &other)
        };
        open()
            .execute("UPDATE connector_core SET digest=?,pending=?", pair)
            .unwrap();
        let host = start(d.path());
        polls_after(&fake, 1);
        stop(host);
        let observed: (Vec<u8>, Option<Vec<u8>>) = open()
            .query_row("SELECT digest,pending FROM connector_core", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(observed, (digest, None));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn swapping_telegram_accounts_keeps_identical_chat_and_message_numbers_independent() {
    let d = profile();
    let (tx, rx) = std::sync::mpsc::channel();
    let (model, calls) = observing_model(move |body| tx.send(body["input"].to_string()).unwrap());
    let mut inputs = Vec::new();
    let other = TOKEN.replacen("4242:", "5252:", 1);
    for (token, id, text) in [
        (TOKEN, 1, "first orchard"),
        (other.as_str(), 1, "second garden"),
        (TOKEN, 2, "return here"),
    ] {
        let fake = Fake::start();
        fake.with(|s| s.account_token = Some(token.into()));
        configure(d.path(), json!({"token":token,"loopback":fake.port}), model);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        fake.push(dm(100 + id, id, PERSON, text, now));
        let host = start(d.path());
        let sent = fake.wait_for(LIMIT, |s| !s.posted.is_empty());
        if sent {
            polls_after(&fake, 1);
        }
        stop(host);
        assert!(sent);
        inputs.push(rx.recv_timeout(LIMIT).unwrap());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(inputs[1].contains("second garden"));
    assert!(!inputs[1].contains("first orchard"));
    assert!(inputs[2].contains("first orchard"));
    assert!(!inputs[2].contains("second garden"));
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
