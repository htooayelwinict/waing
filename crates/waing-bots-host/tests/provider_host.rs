#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Run the installed entry point with synthetic credentials on stdin and real SDK turns.
#[path = "../../waing-bots-transport/tests/support/mod.rs"]
mod support;
use waing_bots_host::turns::Audience::Owner;
use waing_bots_transport::Origin;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use support::{Fake, reply};

fn profile() -> tempfile::TempDir {
    let d = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let h = waing_bots_host::open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    d
}
fn port(fake: &Fake) -> u16 {
    let Origin::Loopback(p) = fake.origin() else {
        unreachable!()
    };
    p
}
fn model() -> Fake {
    let stream = [
        json!({"type":"response.created","response":{"id":"resp_x"}}),
        json!({"type":"response.output_text.delta","delta":"Fixed it"}),
        json!({"type":"response.completed","response":{"id":"resp_x","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Fixed it"}]}],"usage":{"input_tokens":7,"output_tokens":3}}}),
    ].map(|v|format!("data: {v}\n\n")).concat();
    Fake::new(vec![reply(
        200,
        "Content-Type: text/event-stream\r\n",
        &stream,
    )])
}
fn config(kind: &str, server: &Fake, model: &Fake) -> Value {
    json!({"provider":{"kind":kind,"token":"fixture-only","loopback":port(server),
        "repo":"acme/web","repo_id":777,"workspace":"workspace-1","issue":"issue-1","author":"100"},
        "model":{"name":"gpt-5.4","loopback":port(model)},
        "room":"room","bot":"b","host":"machine","device":"d","people":{"100":"p"},"poll_seconds":1})
}
fn start(root: &Path, config: Value) -> Child {
    let mut host = Command::new(env!("CARGO_BIN_EXE_waing-bots-host"))
        .arg("provider")
        .arg(root)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    host.stdin
        .take()
        .unwrap()
        .write_all(config.to_string().as_bytes())
        .unwrap();
    host
}
fn until_refusal(mut host: Child) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while host.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = host.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stderr = String::from_utf8(host.wait_with_output().unwrap().stderr).unwrap();
    assert!(!stderr.contains("fixture-only"));
    assert_eq!(stderr.trim(), "unauthorized");
}
fn now() -> String {
    String::from_utf8(
        Command::new("date")
            .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .into()
}
fn opened(id: &str, date: &str) -> Option<String> {
    reply(
        200,
        "",
        &json!([{"id":id,"type":"PullRequestEvent","repo":{"id":777,"name":"acme/web"},
      "actor":{"id":100},"payload":{"action":"opened","number":5,"pull_request":{"id":1,"number":5,
       "title":"Fix login","user":{"id":100,"type":"User"},"created_at":date}}}])
        .to_string(),
    )
}
fn stop() -> Option<String> {
    reply(401, "", "{}")
}
fn repository() -> Option<String> {
    reply(200, "", r#"{"id":777,"full_name":"acme/web"}"#)
}
fn db(d: &Path) -> Connection {
    Connection::open(d.join("bots/bots.sqlite3")).unwrap()
}
fn check(d: &Path, thread: &str, state: &str, reason: Option<&str>) {
    let c = db(d);
    assert_eq!(
        c.query_row("SELECT count(*) FROM bot_inbox", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(c.query_row("SELECT count(*) FROM bot_replies WHERE bot='b' AND room='room' AND person='p' AND thread=? AND state=? AND reason IS ?",(thread,state,reason),|r|r.get::<_,i64>(0)).unwrap(),1);
}
#[test]
fn github_replay_at_new_offset_after_restart_advances_without_a_second_send() {
    let d = profile();
    let m = model();
    let date = now();
    let s = Fake::new(vec![
        opened("42", &date),
        repository(),
        reply(201, "", r#"{"id":91}"#),
        stop(),
    ]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    assert!(m.recv().contains("Fix login"));
    assert!(s.recv().starts_with("GET /repos/acme/web/events"));
    assert!(s.recv().starts_with("GET /repos/acme/web "));
    let post = s.recv();
    assert!(
        post.starts_with("POST /repos/acme/web/issues/5/comments ") && post.contains("Fixed it")
    );
    let s = Fake::new(vec![opened("43", &date), stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    for _ in 0..2 {
        assert!(s.recv().starts_with("GET "));
    }
    check(d.path(), "acme/web#5", "delivered", None);
    assert_eq!(
        db(d.path())
            .query_row("SELECT cursor FROM bot_streams", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        44
    );
}
#[test]
fn linear_posts_to_the_issue_and_keeps_only_the_safe_refusal() {
    let d = profile();
    let m = model();
    let page = json!({"data":{"viewer":{"id":"viewer","organization":{"id":"workspace-1"}},"issue":{"id":"issue-1","comments":{
        "nodes":[{"id":"c-1","body":"Fix login","createdAt":now(),"user":{"id":"100"}}],"pageInfo":{"hasNextPage":false}}}}});
    let s = Fake::new(vec![
        reply(200, "", &page.to_string()),
        reply(200, "", &page.to_string()),
        reply(200, "", r#"{"data":{"commentCreate":{"success":false}}}"#),
        stop(),
    ]);
    until_refusal(start(d.path(), config("linear", &s, &m)));
    assert!(m.recv().contains("Fix login"));
    assert!(s.recv().starts_with("POST /graphql "));
    assert!(s.recv().contains("query IssueScope"));
    let post = s.recv();
    assert!(post.contains("issue-1") && post.contains("Fixed it"));
    check(
        d.path(),
        "issue-1",
        "refused",
        Some("commentCreate.success=false"),
    );
}
#[test]
fn github_cut_answer_is_unknown_and_never_retried() {
    let d = profile();
    let m = model();
    let date = now();
    let s = Fake::new(vec![opened("42", &date), repository(), None, stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    let s = Fake::new(vec![opened("42", &date), stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    for _ in 0..2 {
        assert!(s.recv().starts_with("GET "));
    }
    check(d.path(), "acme/web#5", "unknown", None);
}
#[test]
fn github_retry_deadline_survives_restart() {
    let d = profile();
    let m = model();
    let s = Fake::new(vec![
        opened("42", &now()),
        repository(),
        reply(429, "Retry-After: 60\r\n", "{}"),
        stop(),
    ]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    let s = Fake::new(vec![stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    assert!(s.recv().starts_with("GET "));
    check(d.path(), "acme/web#5", "held", Some("rateLimited"));
    let until: i64 = db(d.path())
        .query_row("SELECT retry_at FROM bot_replies", [], |r| r.get(0))
        .unwrap();
    assert!(until > waing_bots_transport::rest::unix_time() * 1000);
}

// The process here is a real Bridge with the same GitHub transport and profile.
// Only the subprocess can arm a cut. Never expose crash injection in the host.
use waing_bots_host::bridge::{Agent, Ask, Binding, Bridge};
use waing_bots_transport::{PollError, Provider, Sent, Update, github::GitHub};

struct Stopped(GitHub, String);
fn cut(requested: &str, point: &str) {
    if requested == point {
        // SIGKILL skips unwinding and database cleanup.
        unsafe {
            nix::libc::kill(nix::libc::getpid(), nix::libc::SIGKILL);
        }
        unreachable!()
    }
}
impl Provider for Stopped {
    fn origin(&self) -> &'static str {
        self.0.origin()
    }
    fn account(&self) -> &str {
        self.0.account()
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        let updates = self.0.poll(after, wait)?;
        cut(&self.1, "read");
        Ok(updates)
    }
    fn acknowledge(&mut self, id: i64) {
        cut(&self.1, "commit");
        self.0.acknowledge(id);
        cut(&self.1, "ack")
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        cut(&self.1, "intent");
        let sent = self.0.send(thread, text);
        cut(&self.1, "wire");
        sent
    }
}
struct Turn(String, waing_bots_host::Host);
impl Agent for Turn {
    fn answer(&mut self, ask: &Ask) -> Option<String> {
        assert_eq!(ask.text, "Fix login");
        cut(&self.0, "turn");
        if self.0 == "held" {
            self.1.sharing(&Owner, true, false).unwrap();
        }
        Some("Fixed it".into())
    }
}
#[test]
fn cut_child() {
    let Ok(point) = std::env::var("WP7C_TEST_CUT") else {
        return;
    };
    let root = std::env::var("WP7C_ROOT").unwrap();
    let port = std::env::var("WP7C_PORT").unwrap().parse().unwrap();
    let host = waing_bots_host::open(Path::new(&root)).unwrap();
    let p = GitHub::new(
        "fixture-only",
        Origin::Loopback(port),
        "acme/web",
        777,
        &[100],
    )
    .unwrap();
    let binding = Binding {
        room: "room".into(),
        bot: "b".into(),
        host: "machine".into(),
        device: "d".into(),
        people: vec![("100".into(), "p".into())],
    };
    let time = waing_bots_transport::rest::unix_time() * 1000;
    let mut bridge = Bridge::new(
        host.clone(),
        Stopped(p, point.clone()),
        binding,
        vec![],
        time,
    )
    .unwrap();
    bridge.recover().unwrap();
    let mut agent = Turn(point.clone(), host);
    let result = bridge
        .step(&mut agent, time, Duration::from_secs(1))
        .unwrap();
    assert_eq!(result.turns, 1);
    if point == "held" {
        assert_eq!(result.replies, 0);
        cut(&point, "held");
    }
    assert_eq!(result.replies, 1);
    cut(&point, "settled");
}
#[test]
fn kill_at_each_boundary_then_reopen_with_packaged_host() {
    use std::os::unix::process::ExitStatusExt;
    for (point, state, reason) in [
        ("read", "delivered", None),
        ("commit", "failed", Some("hostStopped")),
        ("ack", "failed", Some("hostStopped")),
        ("turn", "failed", Some("hostStopped")),
        ("held", "delivered", None),
        ("intent", "unknown", None),
        ("wire", "unknown", None),
        ("settled", "delivered", None),
    ] {
        let d = profile();
        let date = now();
        let receipt = reply(201, "", r#"{"id":91}"#);
        let mut replies = vec![opened("42", &date)];
        if matches!(point, "wire" | "settled") {
            replies.push(receipt.clone());
        }
        let first = Fake::new(replies);
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cut_child", "--nocapture"])
            .env("WP7C_TEST_CUT", point)
            .env("WP7C_ROOT", d.path())
            .env("WP7C_PORT", port(&first).to_string())
            .output()
            .unwrap();
        assert_eq!(
            child.status.signal(),
            Some(nix::libc::SIGKILL),
            "{point}: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(first.recv().starts_with("GET "));
        if matches!(point, "wire" | "settled") {
            assert!(first.recv().starts_with("POST "));
        }
        let mut responses = vec![];
        if point == "held" {
            waing_bots_host::open(d.path())
                .unwrap()
                .sharing(&Owner, true, true)
                .unwrap();
            responses.push(repository());
            responses.push(receipt.clone());
        }
        responses.push(opened("42", &date));
        if point == "read" {
            responses.push(repository());
            responses.push(receipt);
        }
        responses.push(stop());
        let s = Fake::new(responses);
        let m = model();
        until_refusal(start(d.path(), config("github", &s, &m)));
        if point == "held" {
            assert!(s.recv().starts_with("GET /repos/acme/web "));
            assert!(s.recv().starts_with("POST "));
        }
        assert!(s.recv().starts_with("GET "));
        if point == "read" {
            assert!(s.recv().starts_with("GET /repos/acme/web "));
            assert!(s.recv().starts_with("POST "));
        }
        assert!(s.recv().starts_with("GET "));
        check(d.path(), "acme/web#5", state, reason);
    }
}

#[test]
fn rejected_author_and_stale_event_never_reach_the_model() {
    let d = profile();
    let m = model();
    let stale = opened("41", "2001-01-01T00:00:00Z");
    let s = Fake::new(vec![stale, opened("42", &now()), stop()]);
    let mut settings = config("github", &s, &m);
    settings["people"] = json!({"999":"p"});
    until_refusal(start(d.path(), settings));
    for _ in 0..3 {
        assert!(s.recv().starts_with("GET "));
    }
    assert_eq!(
        db(d.path())
            .query_row("SELECT count(*) FROM bot_replies", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn http_refusal_preserves_status_without_provider_text() {
    let d = profile();
    let m = model();
    let s = Fake::new(vec![
        opened("42", &now()),
        repository(),
        reply(403, "", r#"{"message":"fixture-only"}"#),
        stop(),
    ]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    check(d.path(), "acme/web#5", "refused", Some("http:403"));
}

#[test]
fn after_rate_limit_a_held_reply_sends_once_before_the_next_poll() {
    let d = profile();
    let m = model();
    let s = Fake::new(vec![
        opened("42", &now()),
        repository(),
        reply(429, "Retry-After: 60\r\n", "{}"),
        stop(),
    ]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    let c = db(d.path());
    assert_eq!(
        c.execute("UPDATE bot_replies SET retry_at=1 WHERE state='held'", [])
            .unwrap(),
        1
    );
    drop(c);
    let s = Fake::new(vec![repository(), reply(201, "", r#"{"id":92}"#), stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    assert!(s.recv().starts_with("GET /repos/acme/web "));
    assert!(
        s.recv()
            .starts_with("POST /repos/acme/web/issues/5/comments ")
    );
    assert!(s.recv().starts_with("GET "));
    check(d.path(), "acme/web#5", "delivered", None);
}

#[test]
fn restart_rechecks_the_repository_id_before_draining_a_held_reply() {
    let d = profile();
    let m = model();
    let s = Fake::new(vec![
        opened("42", &now()),
        repository(),
        reply(429, "Retry-After: 60\r\n", "{}"),
        stop(),
    ]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    assert_eq!(db(d.path()).execute("UPDATE bot_replies SET retry_at=1 WHERE state='held'", []).unwrap(), 1);
    let s = Fake::new(vec![reply(200, "", r#"{"id":778,"full_name":"acme/web"}"#), stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    assert!(s.recv().starts_with("GET /repos/acme/web "));
    assert!(s.recv().starts_with("GET /repos/acme/web/events"));
    check(d.path(), "acme/web#5", "refused", Some("refused"));
}

#[test]
fn restart_rechecks_the_selected_project_before_a_linear_mutation() {
    let d = profile();
    let m = model();
    let mut page = json!({"data":{"viewer":{"id":"viewer","organization":{"id":"workspace-1"}},
        "issue":{"id":"issue-1","project":{"id":"project-1"},"comments":{
            "nodes":[{"id":"c-1","body":"Fix login","createdAt":now(),"user":{"id":"100"}}],
            "pageInfo":{"hasNextPage":false}}}}});
    let settings = |server:&Fake| {
        let mut cfg = config("linear", server, &m);
        cfg["provider"]["project_id"] = json!("project-1");
        cfg
    };
    let s = Fake::new(vec![
        reply(200, "", &page.to_string()), reply(200, "", &page.to_string()),
        reply(429, "Retry-After: 60\r\n", "{}"), stop(),
    ]);
    until_refusal(start(d.path(), settings(&s)));
    assert_eq!(db(d.path()).execute("UPDATE bot_replies SET retry_at=1 WHERE state='held'", []).unwrap(), 1);
    page["data"]["issue"]["project"]["id"] = json!("project-2");
    let s = Fake::new(vec![reply(200, "", &page.to_string()), stop()]);
    until_refusal(start(d.path(), settings(&s)));
    assert!(s.recv().contains("query IssueScope"));
    assert!(s.recv().contains("query IssueComments"));
    check(d.path(), "issue-1", "refused", Some("refused"));
}

#[test]
fn held_wp7b_reply_survives_the_schema_upgrade() {
    let d = profile();
    let m = model();
    let s = Fake::new(vec![
        opened("42", &now()),
        repository(),
        reply(429, "Retry-After: 60\r\n", "{}"),
        stop(),
    ]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    db(d.path())
        .execute_batch(
            "ALTER TABLE bot_replies DROP COLUMN retry_at; UPDATE bot_replies SET reason=NULL;",
        )
        .unwrap();
    let s = Fake::new(vec![repository(), reply(201, "", r#"{"id":94}"#), stop()]);
    until_refusal(start(d.path(), config("github", &s, &m)));
    assert!(s.recv().starts_with("GET /repos/acme/web "));
    assert!(s.recv().starts_with("POST "));
    check(d.path(), "acme/web#5", "delivered", None);
}

#[test]
fn retry_after_is_measured_from_the_answer_not_the_start_of_the_poll() {
    use waing_bots_transport::rest::SendDetail;
    struct Delayed(GitHub);
    impl Provider for Delayed {
        fn origin(&self) -> &'static str {
            self.0.origin()
        }
        fn account(&self) -> &str {
            self.0.account()
        }
        fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
            let updates = self.0.poll(after, wait)?;
            std::thread::sleep(Duration::from_millis(125));
            Ok(updates)
        }
        fn send(&mut self, thread: &str, text: &str) -> Sent {
            std::thread::sleep(Duration::from_millis(125));
            self.0.send(thread, text)
        }
        fn last_send(&self) -> Option<&SendDetail> {
            self.0.last_send()
        }
    }
    let d = profile();
    let s = Fake::new(vec![
        opened("42", &now()),
        reply(429, "Retry-After: 60\r\n", "{}"),
    ]);
    let host = waing_bots_host::open(d.path()).unwrap();
    let p = GitHub::new("fixture-only", s.origin(), "acme/web", 777, &[100]).unwrap();
    let binding = Binding {
        room: "room".into(),
        bot: "b".into(),
        host: "machine".into(),
        device: "d".into(),
        people: vec![("100".into(), "p".into())],
    };
    let at = waing_bots_transport::rest::unix_time() * 1000;
    let mut bridge = Bridge::new(host.clone(), Delayed(p), binding, vec![], at).unwrap();
    let mut agent = Turn("ok".into(), host);
    bridge.step(&mut agent, at, Duration::from_secs(1)).unwrap();
    let until: i64 = db(d.path())
        .query_row("SELECT retry_at FROM bot_replies", [], |r| r.get(0))
        .unwrap();
    assert!(until >= at + 60250, "delay was {}ms", until - at);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
