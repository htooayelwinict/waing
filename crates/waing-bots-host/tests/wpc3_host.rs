#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::turns::Audience;
use serde_json::{Value, json};
use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const HOST: &str = env!("CARGO_BIN_EXE_waing-bots-host");
struct Server(tempfile::TempDir, Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.1.kill();
        let _ = self.1.wait();
    }
}
fn list() -> Value {
    json!({"major":1,"action":"bots.list","target":"local","operation_id":"ls","expected_revision":0})
}
impl Server {
    fn start(root: tempfile::TempDir) -> Self {
        let child = Command::new(HOST)
            .env_clear()
            .arg("serve")
            .arg(root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut s = Self(root, child);
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            assert!(s.1.try_wait().unwrap().is_none());
            if s.exchange(&list()).is_some() {
                return s;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn exchange(&self, data: &Value) -> Option<Value> {
        // Private frames are canonical: sorted keys.
        self.raw(waing_bots_wire::canonical(data).as_bytes())
    }
    /// The frame body exactly as given.
    fn raw(&self, body: &[u8]) -> Option<Value> {
        let mut child = Command::new(HOST)
            .env_clear()
            .arg("exchange")
            .arg(self.0.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(&[&(body.len() as u32).to_be_bytes()[..], body].concat());
        let out = child.wait_with_output().unwrap();
        if !out.status.success() {
            return None;
        }
        assert_eq!(
            u32::from_be_bytes(out.stdout[..4].try_into().unwrap()) as usize,
            out.stdout.len() - 4
        );
        Some(serde_json::from_slice(&out.stdout[4..]).unwrap())
    }
    fn call(&self, req: &Value) -> Value {
        self.exchange(req).unwrap()
    }
    fn fixture() -> (Self, Value) {
        let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let s = Self::start(root);
        let v=s.call(&json!({"major":1,"action":"bots.create","name":"Atlas","operation_id":"one","target":"local","expected_revision":0}));
        let bot = &v["view"]["bot"]["id"];
        assert!(bot.is_string(), "{v}");
        let roster = s.call(&list())["view"]["roster_id"].clone();
        (s, json!({"panel":"status","bot":bot,"roster":roster}))
    }
}

#[test]
fn owner_views_require_current_profile_and_do_not_enable_work() {
    let (s, q) = Server::fixture();
    let response = s.call(&q);
    assert_eq!(response["panel"], "status", "{response}");
    assert_eq!(response["data"]["unfinished"], 0);
    assert_eq!(response["data"]["enabled"], true);
    let mut wrong = q.clone();
    wrong["roster"] = json!("0".repeat(32));
    assert_eq!(s.call(&wrong)["error"], "stale_revision");
    let mut foreign = q.clone();
    foreign["viewer"] = json!("another");
    assert!(s.call(&foreign)["error"].is_string());
    let v=s.call(&json!({"major":1,"action":"settings.update","enabled":false,"operation_id":"off","target":"local","expected_revision":1}));
    assert_eq!(v["view"]["enabled"], false);
    assert_eq!(s.call(&q)["data"]["enabled"], false);
    let mut request = q;
    for action in ["home", "side"] {
        request["panel"] = json!(action);
        assert_eq!(s.call(&request)["error"], "bots_disabled");
    }
    assert_eq!(s.call(&list())["view"]["enabled"], false);
}

#[test]
fn picture_and_chats_use_live_ids_and_refuse_retired_roots() {
    let (s, mut q) = Server::fixture();
    q["panel"] = json!("home");
    let first = s.call(&q)["data"]["id"].clone();
    assert!(first.is_string());
    assert_eq!(s.call(&q)["data"]["id"], first);
    q["panel"] = json!("side");
    let side = s.call(&q)["data"]["id"].clone();
    assert!(side.is_string() && side != first);
    q["panel"] = json!("adopt");
    q["session"] = first;
    q["next"] = side.clone();
    assert_eq!(s.call(&q)["data"]["id"], side);
    assert!(s.call(&q)["error"].is_string());
    q.as_object_mut().unwrap().remove("next");
    q.as_object_mut().unwrap().remove("session");
    q["panel"] = json!("avatar");
    q["text"] = json!("mascot:A1");
    assert_eq!(s.call(&q)["data"]["avatar"], "mascot:A1");
    q.as_object_mut().unwrap().remove("text");
    q["panel"] = json!("detail");
    let view = s.call(&q);
    assert_eq!(view["data"]["avatar"], "mascot:A1");
    assert_eq!(view["data"]["chats"][0]["id"], side);
}

#[test]
fn saved_activity_is_scoped_and_only_recorded_results_are_final() {
    let (mut s, mut q) = Server::fixture();
    s.1.kill().unwrap();
    s.1.wait().unwrap();
    let root = std::mem::replace(&mut s.0, tempfile::tempdir().unwrap());
    let h = waing_bots_host::open(root.path()).unwrap();
    for (bot, room, item) in [
        (q["bot"].as_str().unwrap(), "private", "review"),
        ("other", "elsewhere", "excluded"),
    ] {
        h.create_room(room, bot).unwrap();
        h.add_item(room, item, item, 1).unwrap();
        h.delegate(item, &Audience::Owner, item, 0).unwrap();
        let seq = h.post(room, &Audience::Owner, item, 0).unwrap();
        h.record_in_turn(
            room,
            seq,
            waing_bots_host::schedules::Event {
                rule: item,
                key: item,
                at: 1,
                subject: None,
            },
        )
        .unwrap();
    }
    drop(h);
    let s = Server::start(root);
    q["panel"] = json!("activity");
    let response = s.call(&q);
    assert_eq!(response["panel"], "activity", "{response}");
    let v = &response["data"];
    assert_eq!(v["items"][0]["title"], "review");
    assert_eq!(v["work"][0]["state"], "reserved");
    assert_eq!(v["history"][0]["rule"], "review");
    assert_eq!(v["history"][0]["status"], "completed");
    assert_eq!(v["replies"], json!([]));
    assert!(!v.to_string().contains("excluded"));
    assert_eq!(s.call(&q), response);
}
// WP9-1: a panel request is taken only in canonical form (sorted keys).
#[test]
fn a_panel_request_with_its_keys_out_of_order_is_refused() {
    let (s, q) = Server::fixture();
    let (bot, roster) = (&q["bot"], &q["roster"]);
    let sorted = format!(r#"{{"bot":{bot},"panel":"status","roster":{roster}}}"#);
    let answer = s.raw(sorted.as_bytes()).expect("the canonical request is answered");
    assert!(answer.get("error").is_none(), "{answer}");
    let reordered = format!(r#"{{"roster":{roster},"panel":"status","bot":{bot}}}"#);
    if let Some(answer) = s.raw(reordered.as_bytes()) {
        assert!(answer.to_string().contains("invalid_request"), "{answer}");
    }
}
#[test]
fn owner_status_counts_only_this_bots_durable_claims_after_restart() {
    use waing_bots_host::turns::{Audience, Card};
    let (mut s, q) = Server::fixture();
    let v=s.call(&json!({"major":1,"action":"bots.create","name":"Other","operation_id":"two","target":"local","expected_revision":1}));
    s.1.kill().unwrap();
    s.1.wait().unwrap();
    let root = std::mem::replace(&mut s.0, tempfile::tempdir().unwrap());
    let h = waing_bots_host::open(root.path()).unwrap();
    for (bot, op) in [
        (q["bot"].as_str().unwrap(), "owner"),
        (v["view"]["bot"]["id"].as_str().unwrap(), "other"),
    ] {
        let chats = h.chats(bot, Audience::Owner);
        let home = chats.home("waing").unwrap();
        let card = Card {
            id: op,
            text: "unfinished",
            sender: "owner",
            ..Default::default()
        };
        chats.enqueue(&home.id, &card, false, false).unwrap();
        assert!(chats.claim(&home.id, op).unwrap().is_some());
    }
    drop(h);
    let s = Server::start(root);
    assert_eq!(s.call(&q)["data"]["unfinished"], 1);
}

#[test]
fn saved_activity_shows_pending_rooms_and_owner_memory_changes() {
    let (mut s, mut q) = Server::fixture();
    s.1.kill().unwrap();
    s.1.wait().unwrap();
    let root = std::mem::replace(&mut s.0, tempfile::tempdir().unwrap());
    let h = waing_bots_host::open(root.path()).unwrap();
    let bot = q["bot"].as_str().unwrap();
    h.create_room("crew", bot).unwrap();
    h.post("crew", &Audience::Owner, "ready for review", 0)
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    h.edit_memory(bot, &Audience::Owner, 0, "remember cobalt", now)
        .unwrap();
    drop(h);
    let s = Server::start(root);
    q["panel"] = json!("activity");
    let v = s.call(&q);
    assert_eq!(v["data"]["rooms"][0]["pending"], 1);
    assert_eq!(v["data"]["memory"]["changes"][0]["by"], "owner");
    assert_eq!(v["data"]["memory"]["text"], "remember cobalt");
}

#[test]
fn large_unicode_history_keeps_the_detail_and_current_home_available() {
    use waing_bots_host::turns::Card;
    let (mut s, mut q) = Server::fixture();
    s.1.kill().unwrap();
    s.1.wait().unwrap();
    let root = std::mem::replace(&mut s.0, tempfile::tempdir().unwrap());
    let h = waing_bots_host::open(root.path()).unwrap();
    let chats = h.chats(q["bot"].as_str().unwrap(), Audience::Owner);
    let home = chats.home("waing").unwrap();
    let text = "🌐".repeat(1200);
    let trace=json!({"result":text,"cancelled":false,"transcript":[{"role":"assistant","stop_reason":"stop"}]}).to_string();
    for i in 0..7 {
        let id = if i == 0 {
            home.id.clone()
        } else {
            chats.side("waing", "waing", &[], false).unwrap().id
        };
        for j in 0..20 {
            let op = format!("op-{i}-{j}");
            let card = Card {
                id: &op,
                text: &text,
                sender: "owner",
                ..Default::default()
            };
            chats.enqueue(&id, &card, false, false).unwrap();
            assert!(chats.claim(&id, &op).unwrap().is_some());
            chats.finish(&id, &op, &trace).unwrap();
        }
    }
    drop(h);
    let s = Server::start(root);
    q["panel"] = json!("detail");
    let response = s.call(&q);
    assert_eq!(response["panel"], "detail");
    assert_eq!(response["data"]["chats"][0]["id"], home.id);
    assert_eq!(response["data"]["chats"].as_array().unwrap().len(), 7);
}

#[test]
fn scheduled_replies_distinguish_a_held_answer_from_a_turn_lost_at_restart() {
    use waing_bots_host::{ingress::Event, outbox::Reply};
    let (mut s, mut q) = Server::fixture();
    s.1.kill().unwrap();
    s.1.wait().unwrap();
    let root = std::mem::replace(&mut s.0, tempfile::tempdir().unwrap());
    let h = waing_bots_host::open(root.path()).unwrap();
    let room = "home";
    let bot = q["bot"].as_str().unwrap();
    h.create_room(room, bot).unwrap();
    let event = Event {
        actor: waing_bots_wire::Actor {
            bot: bot.into(),
            host: "local".into(),
            origin: "telegram".into(),
            tenant: "local".into(),
            person: "owner".into(),
            role: "owner".into(),
            grant_revision: 0,
            policy_revision: 0,
        },
        room,
        account: "test",
        installation: "app",
        device: "desktop",
        thread: "private-thread",
        id: "private-id",
        body: "private-request",
        expires: i64::MAX,
    };
    for (revision, rule) in [(0, "held"), (1, "interrupted")] {
        let seq = h.post(room, &Audience::Owner, rule, revision).unwrap();
        let run = h
            .record_in_turn(
                room,
                seq,
                waing_bots_host::schedules::Event {
                    rule,
                    key: rule,
                    at: revision + 1,
                    subject: None,
                },
            )
            .unwrap();
        h.owe_scheduled(run, &event, event.thread, i64::MAX)
            .unwrap();
        assert_eq!(h.scheduled_reply(run).unwrap(), Some(Reply::Pending));
        if rule == "held" {
            assert_eq!(
                h.answer_scheduled(run, || Some("private-answer".into()))
                    .unwrap(),
                Reply::Held
            );
        }
    }
    drop(h);
    let s = Server::start(root);
    q["panel"] = json!("activity");
    let response = s.call(&q);
    assert_eq!(
        response["data"]["replies"],
        json!([{"state":"not_sent"},{"state":"held"}]),
        "{response}"
    );
    assert!(!response.to_string().contains("private-"));
    assert_eq!(s.call(&q), response);
}

#[path = "wpc5/items.rs"]
mod item_controls;

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
