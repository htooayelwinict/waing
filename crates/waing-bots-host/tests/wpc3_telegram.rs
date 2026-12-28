#![cfg(any(target_os = "macos", target_os = "linux"))]
//! The app daemon and its real owner IPC, with both providers on loopback.
#[path = "support/fake_telegram.rs"]
mod fake_telegram;

use waing_bots_host::turns::Audience::Owner;
use fake_telegram::{Fake, TOKEN, dm};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HOST: &str = env!("CARGO_BIN_EXE_waing-bots-host");
const WAIT: Duration = Duration::from_secs(15);

// A Responses stream, or a terminal Telegram poll error. Count actual requests.
fn endpoint(status: u16) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read_exact(&mut byte).is_err() {
                    return;
                }
                head.push(byte[0]);
            }
            let len = String::from_utf8_lossy(&head)
                .to_ascii_lowercase()
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            socket.read_exact(&mut vec![0; len]).unwrap();
            seen.fetch_add(1, SeqCst);
            if status != 200 {
                let body = json!({"ok":false,"error_code":status,"description":TOKEN}).to_string();
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                continue;
            }
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            for event in [
                json!({"type":"response.created","response":{"id":"resp_x"}}),
                json!({"type":"response.output_text.delta","delta":"cobalt"}),
                json!({"type":"response.completed","response":{"id":"resp_x","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"cobalt"}]}],"usage":{"input_tokens":7,"output_tokens":3}}}),
            ] {
                let _ = write!(socket, "data: {event}\n\n");
            }
        }
    });
    (port, requests)
}

fn frame(body: &Value) -> Vec<u8> {
    let bytes = waing_bots_wire::canonical(body).into_bytes();
    [&(bytes.len() as u32).to_be_bytes()[..], &bytes].concat()
}

fn seed(host: &waing_bots_host::Host, body: Value) {
    host.apply(waing_bots_wire::Command {
        actor: waing_bots_wire::Actor {
            bot: body["target"].as_str().unwrap().into(),
            host: "local".into(),
            origin: "terminal".into(),
            tenant: "local".into(),
            person: "owner".into(),
            role: "owner".into(),
            grant_revision: 0,
            policy_revision: 0,
        },
        request: waing_bots_wire::decode(&frame(&body)).unwrap(),
    })
    .unwrap();
}

fn gate(bot: Option<&str>, enabled: bool, rev: u64) -> Value {
    let mut req = match bot {
        Some(id) => json!({"action":"bots.update","target":id,"paused":!enabled}),
        None => json!({"action":"settings.update","target":"local","enabled":enabled}),
    };
    req["major"] = 1.into();
    req["expected_revision"] = rev.into();
    req["operation_id"] = format!("switch{rev}").into();
    req
}

fn exchange(root: &Path, body: &Value) -> Option<Value> {
    let mut child = Command::new(HOST)
        .env_clear()
        .arg("exchange")
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(&frame(body));
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return None;
    }
    assert!(!String::from_utf8_lossy(&out.stdout).contains("fake-token"));
    assert_eq!(
        u32::from_be_bytes(out.stdout[..4].try_into().unwrap()) as usize,
        out.stdout.len() - 4
    );
    Some(serde_json::from_slice(&out.stdout[4..]).unwrap())
}

fn until<T>(reason: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + WAIT;
    loop {
        if let Some(result) = probe() {
            return result;
        }
        assert!(Instant::now() < end, "{reason}");
        thread::sleep(Duration::from_millis(25));
    }
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct App {
    daemon: Daemon,
    root: tempfile::TempDir,
    lease: File,
    activity: Value,
    turns: Arc<AtomicUsize>,
}

impl App {
    fn start(port: u16, paused: bool) -> Self {
        Self::with_mode(port, paused, "serve-app")
    }

    fn with_mode(port: u16, paused: bool, mode: &str) -> Self {
        let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let host = waing_bots_host::open(root.path()).unwrap();
        seed(
            &host,
            json!({"major":1,"action":"bots.create","name":"Atlas","target":"local",
            "operation_id":"create","expected_revision":0}),
        );
        let bot = fs::read_dir(root.path().join("bots/homes"))
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .find(|name| name.len() == 32)
            .unwrap();
        host.create_room("private", &bot).unwrap();
        host.sharing(&Owner, true, true).unwrap();
        host.membership("private", &Owner, "p", true, 0).unwrap();
        seed(&host, gate(paused.then_some(&bot), false, 1));
        drop(host);
        let (model, turns) = endpoint(200);
        let config = json!({
            "telegram":{"token":TOKEN,"loopback":port},
            "model":{"name":"gpt-5.4","loopback":model},
            "room":"private","bot":bot,"host":"machine","device":"d",
            "people":{"42":"p"},"poll_seconds":1
        });
        let file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(root.path().join("telegram.json"))
            .unwrap();
        serde_json::to_writer(file, &config).unwrap();
        let mut daemon = Daemon(
            Command::new(HOST)
                .env_clear()
                .arg(mode)
                .arg(root.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let list = until("serve-app did not publish", || {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "serve-app exited before readiness"
            );
            exchange(
                root.path(),
                &json!({"major":1,"action":"bots.list","target":"local",
                "operation_id":"list","expected_revision":0}),
            )
        });
        let lease_name = if mode == "serve-personal" {
            "bots/personal-apps.lock"
        } else {
            "bots/apps.lock"
        };
        let lease = File::open(root.path().join(lease_name)).unwrap();
        lease.try_lock_shared().unwrap();
        let roster = &list["view"]["roster_id"];
        assert!(roster.is_string());
        assert_eq!(list["view"]["bots"][0]["id"], bot);
        let activity = json!({"panel":"activity","bot":bot,"roster":roster});
        Self {
            daemon,
            root,
            lease,
            activity,
            turns,
        }
    }

    fn set(&self, paused: bool, on: bool, rev: u64) {
        let bot = self.activity["bot"].as_str().unwrap();
        let reply = exchange(self.root.path(), &gate(paused.then_some(bot), on, rev)).unwrap();
        assert_eq!(reply["receipt"]["status"], "accepted");
    }

    fn expect(&self, state: &str, delivered: bool) {
        until(state, || {
            let v = exchange(self.root.path(), &self.activity).unwrap();
            assert_eq!(v["panel"], "activity");
            let data = &v["data"];
            let rows = data["replies"].as_array().expect("saved reply list");
            assert!(rows.len() <= 1);
            (data["telegram"] == state
                && (!delivered || data["replies"][0]["state"] == "delivered"))
                .then_some(())
        });
    }

    fn close(mut self, turns: usize) {
        drop(self.lease);
        let exit = until("daemon outlived its last app", || {
            self.daemon.0.try_wait().unwrap()
        });
        assert!(exit.success());
        assert_eq!(self.turns.load(SeqCst), turns);
        waing_bots_host::open(self.root.path()).expect("released host lock");
    }
}

fn round_trip(paused: bool) {
    let fake = Fake::start();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    fake.push(dm(100, 1, 42, "first", now));
    let app = App::start(fake.port, paused);
    app.expect("disabled", false);
    assert!(!fake.wait_for(Duration::from_millis(400), |s| !s.calls.is_empty()));
    app.set(paused, true, 2);
    assert!(
        fake.wait_for(WAIT, |s| !s.posted.is_empty()),
        "no reply after enabling"
    );
    app.expect("running", true);
    assert_eq!(fake.posted(), [(42, "cobalt".into())]);
    // Let a poll begin before Skip. Its response must not start another turn.
    assert!(fake.wait_for(WAIT, |s| {
        s.calls
            .iter()
            .any(|(method, _, body)| method == "getUpdates" && body["offset"] == 101)
    }));
    app.set(false, false, 3);
    app.expect("disabled", false);
    let before = fake.with(|s| s.calls.len());
    fake.push(dm(101, 2, 42, "after skip", now));
    assert!(!fake.wait_for(Duration::from_millis(650), |s| s.calls.len() != before));
    app.close(1);
    assert_eq!(fake.count("sendMessage"), 1);
}

#[test]
fn skipped_telegram_starts_on_enable_and_stops_on_skip() {
    round_trip(false);
}

#[test]
fn paused_bot_resumes_one_telegram_turn_then_honors_skip() {
    round_trip(true);
}

#[test]
fn terminal_poll_errors_leave_the_panel_available_without_disclosing_the_token() {
    for (status, state) in [(401, "auth_error"), (409, "conflict")] {
        let (port, requests) = endpoint(status);
        let app = App::start(port, false);
        app.set(false, true, 2);
        app.expect(state, false);
        app.close(0);
        assert_eq!(requests.load(SeqCst), 1);
    }
}

#[test]
fn restart_uses_the_saved_cursor_and_does_not_repeat_a_telegram_send() {
    let fake = Fake::start();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    fake.push(dm(100, 1, 42, "first", now));
    let mut app = App::start(fake.port, false);
    app.set(false, true, 2);
    app.expect("running", true);
    app.daemon.0.kill().unwrap();
    app.daemon.0.wait().unwrap();
    let before = fake.count("getUpdates");
    fake.push(dm(100, 1, 42, "first", now));
    app.daemon = Daemon(
        Command::new(HOST)
            .env_clear()
            .arg("serve-app")
            .arg(app.root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(fake.wait_for(WAIT, |s| {
        s.calls
            .iter()
            .filter(|(method, _, _)| method == "getUpdates")
            .count()
            > before
    }));
    fake.with(|s| {
        let (_, _, poll) = s
            .calls
            .iter()
            .filter(|(method, _, _)| method == "getUpdates")
            .nth(before)
            .unwrap();
        assert_eq!(poll["offset"], 101);
    });
    app.expect("running", true);
    app.close(1);
    assert_eq!(fake.count("sendMessage"), 1);
}

#[test]
fn a_host_cannot_use_a_store_config_left_over_from_an_earlier_run() {
    let fake = Fake::start();
    let mut app = App::start(fake.port, false);
    app.daemon.0.kill().unwrap();
    app.daemon.0.wait().unwrap();
    let path = app.root.path().join("telegram.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cfg["from_store"] = json!(true);
    cfg["telegram"] = json!({"token":TOKEN});
    cfg["model"] = json!({"name":"gpt-5.4","api_key":"fixture-only"});
    fs::write(path, cfg.to_string()).unwrap();
    app.daemon = Daemon(
        Command::new(HOST)
            .env_clear()
            .arg("serve-app")
            .arg(app.root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let v = until("reopen", || exchange(app.root.path(), &app.activity));
    assert_eq!(v["data"]["telegram"], "not_configured");
    app.close(0);
}

#[test]
fn standard_exchange_waits_for_personal_host_before_reading_a_frame() {
    let fake = Fake::start();
    let app = App::with_mode(fake.port, false, "serve-personal");
    let root = app.root.path();
    let roster = app.activity["roster"].as_str().unwrap();
    let record = root.join("bots/host.lock");
    assert!(matches!(
        File::open(&record).unwrap().try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    fs::remove_file(&record).unwrap();
    until("personal host did not republish its record", || {
        record.exists().then_some(())
    });
    thread::scope(|scope| {
        for (mode, binding) in [
            ("exchange", None),
            ("exchange-roster", Some(roster)),
            ("exchange-provider", Some(roster)),
        ] {
            scope.spawn(move || {
                // No bootstrap or command on stdin. Detect the conflict before
                // attempting to read or forward either.
                let result = Command::new(HOST)
                    .args(["--standard-client", mode])
                    .arg(root)
                    .args(binding)
                    .env_clear()
                    .stdin(Stdio::null())
                    .output()
                    .unwrap();
                assert!(!result.status.success());
                assert!(result.stdout.is_empty());
                assert_eq!(result.stderr, b"personal_host_active\n");
            });
        }
    });
    // A surviving standard UI must not keep a personal host running.
    let old_ui = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join("bots/apps.lock"))
        .unwrap();
    old_ui.try_lock_shared().unwrap();
    app.close(0);
    assert_eq!(fake.with(|state| state.calls.len()), 0);
}

#[test]
fn personal_launch_never_activates_a_configured_telegram_binding() {
    let fake = Fake::start();
    let app = App::with_mode(fake.port, false, "serve-personal");
    app.set(false, true, 2);
    app.close(0);
    assert_eq!(fake.with(|s| s.calls.len()), 0);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
