use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
};

const THREAD: &str = "T1:C1:1800000000.000100:U0BOT";
const TS: &str = "1800000000.000200";
const NOW: i64 = 1800000000;

fn client(origin: Origin) -> Slack {
    Slack::new("xapp-fixture", "xoxb-fixture", "A1", "T1", "U0BOT", &["U1"], origin).unwrap()
}

fn auth() -> Value {
    json!({"ok":true,"team_id":"T1","app_id":"A1","user_id":"U0BOT","bot_id":"B1"})
}

fn actor() -> Value {
    json!({"ok":true,"team_id":"T1","user_id":"U1"})
}

fn grant() -> SearchGrant<'static> {
    SearchGrant::new("A1", "T1", "U1", "xoxp-fixture").unwrap()
}

fn server(answers: Vec<Value>) -> (Slack, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = Origin::Loopback(listener.local_addr().unwrap().port());
    let worker = thread::spawn(move || {
        let mut requests = Vec::new();
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut input = BufReader::new(&stream);
            let mut raw = String::new();
            while !raw.ends_with("\r\n\r\n") { assert!(input.read_line(&mut raw).unwrap() > 0); }
            let len = raw.lines().find_map(|s| {
                s.to_ascii_lowercase().strip_prefix("content-length: ")?.parse::<u64>().ok()
            }).unwrap_or(0);
            input.take(len).read_to_string(&mut raw).unwrap();
            requests.push(raw);
            if !answer.is_null() {
                let body = answer.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(), body).unwrap();
            }
        }
        requests
    });
    (client(origin), worker)
}

fn file_event() -> Value {
    json!({"type":"event_callback","team_id":"T1","api_app_id":"A1","event_time":NOW,
        "event":{"type":"message","subtype":"file_share","user":"U1","channel":"D1",
            "channel_type":"im","ts":TS,"files":[{"id":"F1","user":"U1","user_team":"T1",
                "name":"draft.txt","mimetype":"text/plain","size":42,"is_external":false,
                "url_private":"https://invalid.example/private","preview":"private material"}]}})
}

#[test]
fn attached_metadata_is_exclusive_to_one_pending_authenticated_update() {
    let mut p = client(Origin::Loopback(1));
    let (event_time, message, files) = p.message(&file_event(), NOW).unwrap();
    assert_eq!(message.event, format!("slack:T1:D1:{TS}"));
    assert_eq!(message.thread, "T1:D1:D1:U0BOT");
    assert!(!message.text.is_empty() && !message.text.contains("private"));
    p.pending = Some(Pending { envelope:"envelope".into(), event_time, files,
        update:Update { id:9, message:Some(message) } });
    let view = p.slack_files(9);
    assert_eq!(view, &[FileMetadata { id:"F1".into(), name:"draft.txt".into(),
        media_type:Some("text/plain".into()), size:Some(42) }]);
    assert!(p.message_files(8).is_empty());
    p.acknowledge(8);
    assert_eq!(p.poll_at(Some(8), Duration::ZERO, NOW).unwrap()[0].id, 9);
    assert_eq!(p.message_files(9).len(), 1);
    p.acknowledge(9);
    assert!(p.message_files(9).is_empty());
}

#[test]
fn malformed_external_or_unattributed_files_never_start_an_attachment_only_turn() {
    let p = client(Origin::Loopback(1));
    for (path, value) in [
        ("/api_app_id", json!("A2")), ("/team_id", json!("T9")),
        ("/event/user", json!("U2")), ("/event/subtype", json!("message_changed")),
        ("/event/files/0/id", json!("https://invalid.example")),
        ("/event/files/0/name", json!("../source")), ("/event/files/0/name", json!("a\nb")),
        ("/event/files/0/name", json!("xoxb-fixture")),
        ("/event/files/0/user_team", json!("T2")), ("/event/files/0/user", json!("U2")),
        ("/event/files/0/is_external", json!(true)), ("/event/files/0/size", json!(-2)),
    ] {
        let mut e = file_event();
        *e.pointer_mut(path).unwrap() = value;
        assert!(p.message(&e, NOW).is_none());
    }
    let mut e = file_event();
    e["event"]["files"][0]["mode"] = json!("external");
    e["event"]["text"] = json!("Plain message");
    let (_, msg, files) = p.message(&e, NOW).unwrap();
    assert_eq!(msg.text, "Plain message");
    assert!(files.is_empty());
    let mut e = file_event();
    e["event"]["channel"] = json!("C1");
    assert!(p.message(&e, NOW).is_none());
}

#[test]
fn a_reaction_rechecks_the_installation_and_host_before_the_single_bot_write() {
    let mut p = client(Origin::Loopback(1));
    for (thread, ts, emoji) in [
        ("T2:C1:1800000000.000100:U0BOT", TS, "eyes"),
        ("T1:C1:1800000000.000100:U2", TS, "eyes"),
        (THREAD, "1800000000.000099", "eyes"), (THREAD, "1", "eyes"),
        (THREAD, TS, "https://invalid.example"), (THREAD, TS, "a\nb"),
    ] {
        assert_eq!(p.react(thread, ts, emoji, false, || true), Sent::Refused);
    }
    let (mut p, worker) = server(vec![auth()]);
    let calls = std::cell::Cell::new(0);
    assert_eq!(p.react(THREAD, TS, "eyes", false, || {
        calls.set(calls.get()+1);
        calls.get() == 1
    }), Sent::Refused);
    worker.join().unwrap();
    let mut bot = auth();
    bot.as_object_mut().unwrap().remove("app_id");
    let (mut p, worker) = server(vec![bot, json!({"ok":true,"bot":{"id":"B1",
        "app_id":"A1","team_id":"T1","user_id":"U0BOT"}}), json!({"ok":true})]);
    assert_eq!(p.react(THREAD, TS, "+1", true, || true), Sent::Accepted(format!("C1:{TS}")));
    let seen = worker.join().unwrap();
    assert!(seen[1].starts_with("GET /api/bots.info?bot=B1 "));
    assert!(seen[2].starts_with("POST /api/reactions.remove "));
    assert!(seen.iter().all(|r| r.contains("Authorization: Bearer xoxb-fixture") && !r.contains("xapp-")));
    assert_eq!(serde_json::from_str::<Value>(seen[2].split_once("\r\n\r\n").unwrap().1).unwrap(),
        json!({"name":"+1","channel":"C1","timestamp":TS}));
}

#[test]
fn reactions_preserve_ambiguous_outcomes_and_safe_provider_diagnostics() {
    let mut wrong = auth();
    wrong["app_id"] = json!("A2");
    let (mut p, worker) = server(vec![wrong]);
    assert_eq!(p.react(THREAD, TS, "eyes", false, || true), Sent::Refused);
    worker.join().unwrap();
    for (answer, sent) in [
        (Value::Null, Sent::Unknown),
        (json!({"ok":false,"error":"internal_error"}), Sent::Unknown),
        (json!({"ok":false,"error":"missing_scope"}), Sent::Refused),
        (json!({"ok":false,"error":"ratelimited"}), Sent::NotSent),
    ] {
        let (mut p, worker) = server(vec![auth(), answer]);
        assert_eq!(p.react(THREAD, TS, "eyes", false, || true), sent);
        assert!(worker.join().unwrap()[1].starts_with("POST /api/reactions.add "));
        if sent == Sent::NotSent { assert!(matches!(p.last_send(), Some(SendDetail::RateLimited(_)))); }
    }
}

#[test]
fn no_bot_token_or_different_users_grant_can_stand_in_for_search() {
    let mut p = client(Origin::Loopback(1));
    for token in ["xoxb-fixture", "xapp-fixture", "xoxp-\rbad"] {
        assert!(SearchGrant::new("A1", "T1", "U1", token).is_none());
    }
    assert_eq!(p.search("U1", "a", 10, None, || true), Err(PollError::Unauthorized));
    for (app, team, user) in [("A2","T1","U1"), ("A1","T2","U1"), ("A1","T1","U2")] {
        let other = SearchGrant::new(app, team, user, "xoxp-fixture").unwrap();
        assert_eq!(p.search("U1", "a", 10, Some(&other), || true), Err(PollError::Unauthorized));
    }
    for wrong in [
        json!({"ok":true,"user_id":"U1","team_id":"T2"}),
        json!({"ok":true,"user_id":"U2","team_id":"T1"}),
        json!({"ok":true,"user_id":"U1","team_id":"T1","app_id":"A2"}),
        json!({"ok":true,"user_id":"U1","team_id":"T1","bot_id":"B1"}),
    ] {
        let (mut p, worker) = server(vec![auth(), wrong]);
        assert_eq!(p.search("U1", "a", 10, Some(&grant()), || true), Err(PollError::Unauthorized));
        worker.join().unwrap();
    }
}

fn hit(channel: &str) -> Value {
    json!({"channel":{"id":channel},"ts":TS,"thread_ts":"1800000000.000100",
        "user":"U1","team":"T1","text":"a match","permalink":"https://invalid.example"})
}

fn public(channel: &str) -> Value {
    json!({"ok":true,"channel":{"id":channel,"is_channel":true,"is_member":true,
        "is_private":false,"is_ext_shared":false,"is_shared":false,"context_team_id":"T1"}})
}

#[test]
fn search_has_one_actor_and_only_listed_memberships_in_public_local_channels() {
    let mut private = public("C2");
    private["channel"]["is_private"] = json!(true);
    let mut other = public("C3");
    other["channel"]["is_member"] = json!(false);
    let mut shared = public("C4");
    shared["channel"]["is_ext_shared"] = json!(true);
    let mut foreign = hit("C5");
    foreign["team"] = json!("T2");
    let mut long = hit("C1");
    long["text"] = json!(format!("{} needle", "語".repeat(2000)));
    let matches = json!({"ok":true,"messages":{"matches":[long,hit("C2"),hit("C3"),
        hit("C4"),foreign,hit("D1"),hit("G1")]}});
    let (mut p, worker) = server(vec![auth(), actor(), matches, public("C1"), private, other, shared]);
    let hits = p.search("U1", "needle & from:me", 20, Some(&grant()), || true).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].text.contains("needle") && hits[0].text.chars().count() <= 1502);
    assert_eq!(hits[0].channel, "C1");
    assert_eq!(hits[0].author, "U1");
    assert_eq!(hits[0].root, "1800000000.000100");
    let requests = worker.join().unwrap();
    assert!(requests[2].starts_with("GET /api/search.messages?query=needle%20%26%20from%3Ame&count=20 "));
    assert!(requests[1..].iter().all(|r| r.contains("Authorization: Bearer xoxp-fixture")
        && !r.contains("xoxb-") && !r.contains("xapp-")));
}

#[test]
fn search_withholds_unknown_membership_and_checks_revocation_before_releasing_hits() {
    let mut unknown = public("C1");
    unknown["channel"].as_object_mut().unwrap().remove("is_member");
    let mut wrong = public("C2");
    wrong["channel"]["context_team_id"] = json!("T2");
    let (mut p, worker) = server(vec![auth(), actor(),
        json!({"ok":true,"messages":{"matches":[hit("C1"), hit("C2")]}}), unknown, wrong]);
    assert!(p.search("U1", "match", 20, Some(&grant()), || true).unwrap().is_empty());
    worker.join().unwrap();

    let (mut p, worker) = server(vec![auth(), actor(),
        json!({"ok":true,"messages":{"matches":[hit("C1")]}}), public("C1")]);
    let calls = std::cell::Cell::new(0);
    let answer = p.search("U1", "match", 20, Some(&grant()), || {
        calls.set(calls.get()+1);
        calls.get() <= 4
    });
    assert_eq!(answer, Err(PollError::Unauthorized));
    worker.join().unwrap();
}

#[test]
fn pin_changes_use_the_message_timestamp_and_one_authenticated_write(){
    for (remove,method) in [(false,"add"),(true,"remove")]{
        let (mut p,worker)=server(vec![auth(),json!({"ok":true})]);
        assert_eq!(p.pin("T2:C1:1800000000.000100:U0BOT",TS,remove,||true),Sent::Refused);
        assert_eq!(p.pin(THREAD,TS,remove,||false),Sent::Refused);
        assert_eq!(p.pin(THREAD,TS,remove,||true),Sent::Accepted(format!("C1:{TS}")));
        let seen=worker.join().unwrap();
        assert_eq!(seen.len(),2);
        assert!(seen[1].starts_with(&format!("POST /api/pins.{method} ")));
        assert_eq!(serde_json::from_str::<Value>(seen[1].split_once("\r\n\r\n").unwrap().1).unwrap(),
            json!({"channel":"C1","timestamp":TS}));
    }
}

#[test]
fn scheduled_posts_bind_thread_receipt_and_cancel_only_that_channel(){
    let at=crate::rest::unix_time()+600;
    let (mut p,worker)=server(vec![auth(),json!({"ok":true,"channel":"C1","post_at":at,
        "scheduled_message_id":"Q1"}),auth(),json!({"ok":true})]);
    for invalid in [1,i64::MAX]{
        assert_eq!(p.schedule(THREAD,TS,"later",invalid,||true),Sent::Refused);
    }
    assert_eq!(p.schedule(THREAD,TS,"later",at,||true),Sent::Accepted("Q1".into()));
    assert_eq!(p.cancel_scheduled(THREAD,TS,"bad/id",||true),Sent::Refused);
    assert_eq!(p.cancel_scheduled(THREAD,TS,"Q1",||true),Sent::Accepted("Q1".into()));
    let seen=worker.join().unwrap();
    assert!(seen[1].starts_with("POST /api/chat.scheduleMessage "));
    assert!(seen[3].starts_with("POST /api/chat.deleteScheduledMessage "));
    let body=|i:usize|serde_json::from_str::<Value>(seen[i].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body(1)["thread_ts"],THREAD.split(':').nth(2).unwrap());
    assert_eq!(body(1)["post_at"],at);
    assert_eq!(body(3),json!({"channel":"C1","scheduled_message_id":"Q1"}));
}

#[test]
fn ambiguous_schedule_never_returns_another_channels_receipt(){
    let at=crate::rest::unix_time()+600;
    let (mut p,worker)=server(vec![auth(),json!({"ok":true,"channel":"C2","post_at":at,
        "scheduled_message_id":"Q1"})]);
    assert_eq!(p.schedule(THREAD,TS,"later",at,||true),Sent::Unknown);
    worker.join().unwrap();
}
