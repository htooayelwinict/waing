mod support;

use waing_bots_transport::{Origin, PollError, Provider, Sender, Sent, github::GitHub, rest::SendDetail};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::time::Duration;
use support::{Fake, reply};

fn client(origin: Origin) -> GitHub {
    GitHub::new("fixture", origin, "acme/web", 777, &[100]).unwrap()
}

// The owner opening acme/web#5 in connector-own-pr-trigger.test.ts, with
// GitHub's REST and signed webhook envelopes in place of Orca's cloud relay.
fn opened() -> Value {
    json!({"action":"opened","number":5,
        "repository":{"id":777,"full_name":"acme/web"},"sender":{"id":100,"type":"User"},
        "pull_request":{"id":1,"number":5,"title":"Fix login","user":{"id":100,"type":"User"},
          "created_at":"2026-01-01T00:00:00Z","head":{"ref":"worker/fix-login"}}})
}
fn event(id: &str) -> Value {
    json!({"id":id,"type":"PullRequestEvent","repo":{"id":777,"name":"acme/web"},
        "actor":{"id":100},"payload":{"action":"opened","number":5,"pull_request":opened()["pull_request"]}})
}
fn events(items: Value) -> Option<String> {
    reply(200, "ETag: W/\"batch\"\r\n", &items.to_string())
}

#[test]
fn owner_pr_replays_until_saved_then_sends_etag() {
    let fake = Fake::new(vec![
        events(json!([event("43"), event("42")])),
        reply(304, "", ""),
    ]);
    let mut github = client(fake.origin());
    assert_eq!(github.origin(), "github");
    assert_eq!(github.account(), "777");
    let batch = github
        .poll_at(Some(41), Duration::ZERO, 1_767_225_600)
        .unwrap();
    let req = fake.recv().to_ascii_lowercase();
    assert!(req.starts_with("get /repos/acme/web/events?per_page=100 "));
    assert!(req.contains("authorization: bearer fixture\r\n"));
    assert!(!req.contains("if-none-match:"));
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].id, 42);
    let msg = batch[0].message.as_ref().unwrap();
    assert_eq!(
        msg.sender,
        Some(Sender {
            id: "100".into(),
            bot: false
        })
    );
    assert_eq!(msg.thread, "acme/web#5");
    assert_eq!(msg.text, "Fix login");
    assert_eq!(msg.event, "pr:1:opened");
    assert_eq!(msg, batch[1].message.as_ref().unwrap());
    assert_eq!(
        github
            .poll_at(Some(42), Duration::ZERO, 1_767_225_600)
            .unwrap(),
        batch[1..]
    );
    assert!(
        github
            .poll_at(Some(43), Duration::ZERO, 1_767_225_600)
            .unwrap()
            .is_empty()
    );
    assert!(
        fake.recv()
            .to_ascii_lowercase()
            .contains("if-none-match: w/\"batch\"\r\n")
    );
}

#[test]
fn denied_identity_wrong_repository_stale_id_and_invalid_token_give_nothing() {
    let mut actor = event("42");
    actor["actor"]["id"] = json!(101);
    let mut repo = event("43");
    repo["repo"]["id"] = json!(778);
    let fake = Fake::new(vec![
        events(json!([repo, actor, event("41")])),
        reply(401, "", "{}"),
    ]);
    let mut github = client(fake.origin());
    assert!(
        github
            .poll_at(Some(41), Duration::ZERO, 1_767_225_600)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        github.poll_at(Some(41), Duration::ZERO, 1_767_225_600),
        Err(PollError::Unauthorized)
    );
}
#[test]
fn valid_origin_and_repository_only() {
    assert!(
        GitHub::new(
            "fixture",
            Origin::Provider("api.github.com.bad"),
            "acme/web",
            777,
            &[100]
        )
        .is_none()
    );
    assert!(
        GitHub::new(
            "fixture",
            Origin::Provider("api.github.com"),
            "acme/web",
            777,
            &[100]
        )
        .is_some()
    );
    for name in ["acme/..", "acme/x?redirect", "acme/x/z", "acme/%2e"] {
        assert!(GitHub::new("fixture", Origin::Loopback(1), name, 777, &[100]).is_none());
    }
    assert!(
        GitHub::new(
            "fixture\r\nx: bad",
            Origin::Loopback(1),
            "acme/web",
            777,
            &[100]
        )
        .is_none()
    );
    assert_eq!(
        client(Origin::Loopback(1)).send("other/web#5", "reply"),
        Sent::Refused
    );
}

fn signed(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(b"example").unwrap();
    mac.update(body);
    format!("sha256={:x}", mac.finalize().into_bytes())
}
#[test]
fn authenticates_raw_body_then_checks_signed_time_actor_and_repo() {
    let github = client(Origin::Loopback(1));
    let now = 1_767_225_600;
    let body = opened().to_string();
    let sig = signed(body.as_bytes());
    let verify =
        |raw: &str, signature: &str, at| github.webhook(b"example", raw.as_bytes(), signature, at);
    let inbound = verify(&body, &sig, now).unwrap();
    assert_eq!(inbound.event, "pr:1:opened");
    assert_eq!(inbound.thread, "acme/web#5");
    assert_eq!(inbound.sender.unwrap().id, "100");
    assert_eq!(inbound.text, "Fix login");
    assert!(verify(&body, "", now).is_none());
    assert!(verify(&format!("{body} "), &sig, now).is_none());
    assert!(verify(&body, &sig, now + 301).is_none());
    assert!(verify(&body, &sig, now - 301).is_none());
    for field in ["sender", "repository"] {
        let mut other = opened();
        other[field]["id"] = json!(111);
        let other = other.to_string();
        assert!(verify(&other, &signed(other.as_bytes()), now).is_none());
    }
    assert!(verify("{", &signed(b"{"), now).is_none());
}
#[test]
fn issue_comment_matches_its_reply_target() {
    let mut payload = opened();
    payload.as_object_mut().unwrap().remove("pull_request");
    payload["action"] = json!("created");
    payload["issue"] = json!({"number":5});
    payload["comment"] = json!({"id":315,"body":"hello","user":{"id":100,"type":"User"},"created_at":"2026-01-01T00:00:00Z"});
    let body = payload.to_string();
    let msg = client(Origin::Loopback(1))
        .webhook(
            b"example",
            body.as_bytes(),
            &signed(body.as_bytes()),
            1_767_225_600,
        )
        .unwrap();
    assert_eq!(msg.text, "hello");
    assert_eq!(msg.thread, "acme/web#5");
    assert_eq!(msg.event, "comment:315");
}
#[test]
fn scoped_replies_check_the_current_repo_and_local_watch_before_every_write() {
    let valid = reply(200, "", r#"{"id":777,"full_name":"acme/web"}"#);
    let fake = Fake::new(vec![
        valid.clone(),
        reply(201, "", r#"{"id":61}"#),
        reply(200, "", r#"{"id":778,"full_name":"acme/web"}"#),
        reply(200, "", r#"{"id":777,"full_name":"acme/other"}"#),
        valid,
    ]);
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let watch = active.clone();
    let mut p = client(fake.origin()).with_send_scope(move || watch.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(p.send("acme/web#5", "allowed"), Sent::Accepted("61".into()));
    assert!(fake.recv().starts_with("GET /repos/acme/web "));
    assert!(fake.recv().starts_with("POST /repos/acme/web/issues/5/comments "));
    for _ in 0..2 {
        assert_eq!(p.send("acme/web#5", "held"), Sent::Refused);
        assert!(fake.recv().starts_with("GET /repos/acme/web "));
    }
    active.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(p.send("acme/web#5", "revoked"), Sent::NotSent);
    assert!(fake.recv().starts_with("GET /repos/acme/web "));
}

#[test]
fn repo_read_failure_preserves_the_unsent_reply_and_retry_deadline() {
    let fake = Fake::new(vec![None, reply(200, "", "{}"), reply(429, "Retry-After: 12\r\n", "{}")]);
    let mut p = client(fake.origin()).with_send_scope(|| true);
    for _ in 0..3 {
        assert_eq!(p.send("acme/web#5", "held"), Sent::NotSent);
        assert!(fake.recv().starts_with("GET /repos/acme/web "));
    }
    assert_eq!(p.last_send(), Some(&SendDetail::RateLimited(Duration::from_secs(12))));
}

#[test]
fn accepted_comment_has_provider_receipt() {
    let fake = Fake::new(vec![reply(201, "", r#"{"id":61}"#)]);
    assert_eq!(
        client(fake.origin()).send("acme/web#5", "reply"),
        Sent::Accepted("61".into())
    );
    let req = fake.recv();
    assert!(req.starts_with("POST /repos/acme/web/issues/5/comments "));
    assert!(req.ends_with(r#"{"body":"reply"}"#));
}
#[test]
fn refused_reports_status_without_echoing_provider_body() {
    let fake = Fake::new(vec![reply(422, "", r#"{"message":"fixture"}"#)]);
    let mut github = client(fake.origin());
    assert_eq!(github.send("acme/web#5", "reply"), Sent::Refused);
    assert_eq!(github.last_send(), Some(&SendDetail::Refused(422)));
}
#[test]
fn cut_answer_is_unknown() {
    let fake = Fake::new(vec![None]);
    assert_eq!(
        client(fake.origin()).send("acme/web#5", "reply"),
        Sent::Unknown
    );
    assert!(fake.recv().starts_with("POST "));
}
#[test]
fn closed_socket_never_sent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    assert_eq!(
        client(Origin::Loopback(port)).send("acme/web#5", "reply"),
        Sent::NotSent
    );
}
#[test]
fn throttled_returns_retry_delay() {
    let fake = Fake::new(vec![reply(429, "Retry-After: 7\r\n", "{}"); 2]);
    let mut github = client(fake.origin());
    assert_eq!(
        github.poll_at(None, Duration::ZERO, 1_767_225_600),
        Err(PollError::RateLimited(Duration::from_secs(7)))
    );
    assert_eq!(github.send("acme/web#5", "reply"), Sent::NotSent);
    assert_eq!(
        github.last_send(),
        Some(&SendDetail::RateLimited(Duration::from_secs(7)))
    );
}
#[test]
fn github_403_primary_and_secondary_limits() {
    let reset = waing_bots_transport::rest::unix_time() + 120;
    let fake = Fake::new(vec![
        reply(
            403,
            &format!("X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n"),
            "{}",
        ),
        reply(403, "Retry-After: 17\r\n", "{}"),
    ]);
    let mut github = client(fake.origin());
    assert!(
        matches!(github.poll_at(None,Duration::ZERO,1_767_225_600),Err(PollError::RateLimited(d)) if d.as_secs() > 0 && d.as_secs() <= 120)
    );
    assert_eq!(github.send("acme/web#5", "reply"), Sent::NotSent);
    assert_eq!(
        github.last_send(),
        Some(&SendDetail::RateLimited(Duration::from_secs(17)))
    );
}

#[test]
fn reads_the_older_page_before_advancing_the_cursor() {
    let first: Vec<_> = (43..=142).rev().map(|id| event(&id.to_string())).collect();
    let fake = Fake::new(vec![
        events(json!(first)),
        events(json!([event("42"), event("41")])),
    ]);
    let batch = client(fake.origin())
        .poll_at(Some(41), Duration::ZERO, 1_767_225_600)
        .unwrap();
    assert_eq!(batch.len(), 101);
    assert_eq!(batch[0].id, 42);
    assert_eq!(batch[100].id, 142);
    fake.recv();
    assert!(
        fake.recv()
            .starts_with("GET /repos/acme/web/events?per_page=100&page=2 ")
    );
}

#[test]
fn one_issue_opening_has_the_same_key_on_both_routes() {
    let mut payload = opened();
    payload["issue"] = payload
        .as_object_mut()
        .unwrap()
        .remove("pull_request")
        .unwrap();
    let mut item = event("51");
    item["type"] = json!("IssuesEvent");
    item["payload"] = json!({"action":"opened","issue":payload["issue"]});
    let fake = Fake::new(vec![events(json!([item]))]);
    let mut github = client(fake.origin());
    let batch = github.poll_at(None, Duration::ZERO, 1_767_225_600).unwrap();
    assert_eq!(batch.len(), 1);
    let raw = payload.to_string();
    let msg = github
        .webhook(
            b"example",
            raw.as_bytes(),
            &signed(raw.as_bytes()),
            1_767_225_600,
        )
        .unwrap();
    assert_eq!(msg.event, "issue:1:opened");
    assert_eq!(msg.sender.as_ref().unwrap().id, "100");
    assert_eq!(msg.thread, "acme/web#5");
    assert_eq!(msg.text, "Fix login");
    assert_eq!(batch[0].message.as_ref(), Some(&msg));
}

#[test]
fn incomplete_timeline_does_not_advance_the_validator() {
    let first: Vec<_> = (43..=142).rev().map(|id| event(&id.to_string())).collect();
    let fake = Fake::new(vec![
        events(json!(first)),
        None,
        events(json!([event("42")])),
    ]);
    let mut github = client(fake.origin());
    assert_eq!(
        github.poll_at(Some(41), Duration::ZERO, 1_767_225_600),
        Err(PollError::Unavailable)
    );
    assert_eq!(
        github
            .poll_at(Some(41), Duration::ZERO, 1_767_225_600)
            .unwrap()[0]
            .id,
        42
    );
    fake.recv();
    fake.recv();
    assert!(!fake.recv().to_ascii_lowercase().contains("if-none-match:"));
}

#[test]
fn expired_rest_object_does_not_trigger_even_with_a_new_event_id() {
    let mut old = event("99");
    old["payload"]["pull_request"]["created_at"] = json!("2000-01-01T00:00:00Z");
    let fake = Fake::new(vec![events(json!([old]))]);
    assert!(
        client(fake.origin())
            .poll(Some(41), Duration::ZERO)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn signed_review_comment_is_bound_to_its_repository_pull_and_line() {
    let github=client(Origin::Loopback(1));
    let mut hook=opened();
    hook["action"]=json!("created");
    hook["comment"]=json!({"id":123,"user":{"id":100,"type":"User"},"body":"change this",
        "path":"src/lib.rs","line":12,"side":"RIGHT","created_at":"2026-01-01T00:00:00Z"});
    let receive=|v:&Value|{
        let body=v.to_string();
        github.webhook(b"example",body.as_bytes(),&signed(body.as_bytes()),1_767_225_600)
    };
    let inbound=receive(&hook).unwrap();
    assert_eq!(inbound.event,"review:123");
    assert_eq!(inbound.thread,"acme/web#5");
    assert!(inbound.text.contains("src/lib.rs:12"));
    hook["comment"]["path"]=json!("../outside");
    assert!(receive(&hook).is_none());
    hook["comment"]["path"]=json!("src/lib.rs");
    hook["comment"]["user"]["id"]=json!(200);
    assert!(receive(&hook).is_none());
}

#[test]
fn managed_line_replies_stay_on_the_original_top_level_comment() {
    let fake=Fake::new(vec![
        reply(200,"",r#"{"id":777,"full_name":"acme/web"}"#),
        reply(201,"",r#"{"id":211,"in_reply_to_id":121}"#),
    ]);
    let mut github=client(fake.origin()).with_review_threads().with_send_scope(||true);
    let mut hook=opened();
    hook["action"]=json!("created");
    hook["comment"]=json!({"id":123,"user":{"id":100,"type":"User"},"body":"please check",
        "path":"src/lib.rs","line":12,"side":"RIGHT","created_at":"2026-01-01T00:00:00Z"});
    let receive=|v:&Value|{
        let body=v.to_string();
        github.webhook(b"example",body.as_bytes(),&signed(body.as_bytes()),1_767_225_600)
    };
    assert_eq!(receive(&hook).unwrap().thread,"acme/web#5/review/123");
    for bad in [json!(0),json!("121"),json!(123),Value::Null] {
        hook["comment"]["in_reply_to_id"]=bad;
        assert!(receive(&hook).is_none());
    }
    hook["comment"]["in_reply_to_id"]=json!(121);
    let inbound=receive(&hook).unwrap();
    assert_eq!(inbound.event,"review:123");
    assert_eq!(inbound.thread,"acme/web#5/review/121");
    for invalid in ["acme/web#5/review/0","acme/web#5/review/01","acme/web#5/review/1/foo",
        "other/web#5/review/121","acme/web#0/review/121"] {
        assert_eq!(github.send(invalid,"reply"),Sent::Refused);
    }
    assert_eq!(github.send(&inbound.thread,"reply"),Sent::Accepted("211".into()));
    assert!(fake.recv().starts_with("GET /repos/acme/web "));
    assert!(fake.recv().starts_with("POST /repos/acme/web/pulls/5/comments/121/replies "));
}

#[test]
fn submitted_reviews_use_the_signed_submission_time_and_reviewer() {
    let github=client(Origin::Loopback(1)).with_review_threads();
    let mut hook=opened();
    hook["action"]=json!("submitted");
    hook["review"]=json!({"id":88,"user":{"id":100,"type":"User"},"body":"please fix",
        "state":"changes_requested","submitted_at":"2026-01-01T00:00:00Z"});
    let receive=|v:&Value|{
        let body=v.to_string();
        github.webhook(b"example",body.as_bytes(),&signed(body.as_bytes()),1_767_225_600)
    };
    let message=receive(&hook).unwrap();
    assert_eq!(message.thread,"acme/web#5");
    assert_eq!(message.event,"pr-review:88");
    assert_eq!(message.text,"changes_requested\nplease fix");
    hook["review"]["user"]["id"]=json!(200);
    assert!(receive(&hook).is_none());
    hook["review"]["user"]["id"]=json!(100);
    hook["review"]["state"]=json!("pending");
    assert!(receive(&hook).is_none());
    hook["review"]["state"]=json!("approved");
    hook["review"]["submitted_at"]=json!("2025-01-01T00:00:00Z");
    assert!(receive(&hook).is_none());
}

#[test]
fn opening_filter_applies_to_both_routes_without_hiding_issue_comments() {
    let fake=Fake::new(vec![events(json!([event("42")]))]);
    let mut github=client(fake.origin()).with_open_filter(|id|id!=100);
    assert!(github.poll_at(Some(41),Duration::ZERO,1_767_225_600).unwrap().is_empty());
    let body=opened().to_string();
    assert!(github.webhook(b"example",body.as_bytes(),&signed(body.as_bytes()),1_767_225_600).is_none());
    let comment=json!({"action":"created","repository":{"id":777,"full_name":"acme/web"},
        "sender":{"id":100,"type":"User"},"issue":{"number":5},
        "comment":{"id":4,"user":{"id":100,"type":"User"},"body":"question",
            "created_at":"2026-01-01T00:00:00Z"}}).to_string();
    assert!(github.webhook(b"example",comment.as_bytes(),&signed(comment.as_bytes()),1_767_225_600).is_some());
}
