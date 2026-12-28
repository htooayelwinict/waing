//! Based on Orca linear-issue-comments-pages.test.ts and teammate-connectors.test.ts.
mod support;

use waing_bots_transport::{Origin, PollError, Provider, Sent, linear::Linear, rest::SendDetail};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{net::TcpListener, time::Duration};
use support::{Fake, reply};

const NOW: i64 = 1767225600;
const WAIT: Duration = Duration::from_secs(2);

fn client(origin: Origin) -> Linear {
    Linear::new("fixture", "workspace-1", "issue-1", "ada", origin).unwrap()
}

fn comment(id: &str, at: &str) -> Value {
    json!({"id":id,"body":format!("comment {id}"),"createdAt":at,"user":{"id":"ada","displayName":"Ada"}})
}

fn page(nodes: Vec<Value>, more: bool, cursor: &str) -> Value {
    json!({"data":{"viewer":{"id":"viewer","organization":{"id":"workspace-1"}},"issue":{"id":"issue-1","comments":{
           "nodes":nodes,"pageInfo":{"hasNextPage":more,"endCursor":cursor}}}}})
}

fn response(value: Value) -> Option<String> {
    reply(200, "", &value.to_string())
}

fn read_request(fake: &Fake) -> Value {
    let request = fake.recv();
    assert!(request.starts_with("POST /graphql "));
    assert!(request.contains("Authorization: Bearer fixture\r\n"));
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn moved(id: &str, at: &str) -> Value {
    json!({"id":id,"createdAt":at,"actor":{"id":"ada"},"botActor":null,
        "fromState":{"id":"queued","name":"Queued"},"toState":{"id":"done","name":"Done"},
        "fromTeam":null,"toTeam":null,"fromProject":null,"toProject":null})
}

fn activities(nodes: Vec<Value>) -> Value {
    let mut data = page(vec![], false, "");
    let issue = &mut data["data"]["issue"];
    issue["creator"] = json!({"id":"ada"});
    issue["createdAt"] = json!("2026-01-01T00:00:00.010Z");
    issue["title"] = json!("A later editor's words");
    issue["team"] = json!({"id":"t"});
    issue["project"] = json!({"id":"p"});
    issue["history"] = json!({"nodes":nodes,"pageInfo":{"hasNextPage":false}});
    data
}

#[test]
fn issue_events_require_explicit_supported_kinds_and_leave_legacy_polling_unchanged() {
    for selection in [vec![],vec!["issue_created","issue_created"],vec!["issue_moved","other"],
        vec!["assigned"],vec!["mentioned"],vec!["issue_created "]] {
        assert!(client(Origin::Loopback(1)).with_issue_events(&selection).is_none());
    }
    let activity = activities(vec![moved("h1","2026-01-01T00:00:00.100Z")]);
    let fake = Fake::new(vec![response(activity.clone()), response(activity.clone()), response(activity)]);
    let mut old = client(fake.origin());
    assert!(old.poll_at(None, WAIT, NOW).unwrap().is_empty());
    assert!(read_request(&fake)["query"].as_str().unwrap().contains("query IssueComments"));
    for (kind, event) in [("issue_created","issue_created:issue-1"),("issue_moved","issue_moved:h1")] {
        let mut p = client(fake.origin()).with_issue_events(&[kind]).unwrap();
        let updates = p.poll_at(None, WAIT, NOW).unwrap();
        assert_eq!(updates.len(), 1);
        let message = updates[0].message.as_ref().unwrap();
        assert_eq!(message.event, event);
        assert_eq!(message.thread, "issue-1");
        assert_eq!(message.sender.as_ref().unwrap().id, "ada");
        assert!(!message.direct && !message.text.contains("later editor"));
        assert!(read_request(&fake)["query"].as_str().unwrap().contains("query IssueEvents"));
    }
}

#[test]
fn independently_paged_issue_activity_and_comments_are_stable_across_ack_and_restart() {
    let older = moved("h1","2026-01-01T00:00:00.100Z");
    let newer = moved("h2","2026-01-01T00:00:00.300Z");
    let mut first = activities(vec![newer.clone()]);
    first["data"]["issue"]["history"]["pageInfo"] = json!({"hasNextPage":true,"endCursor":"next"});
    first["data"]["issue"]["comments"]["nodes"] = json!([comment("c1","2026-01-01T00:00:00.200Z")]);
    let mut second = activities(vec![newer, older]);
    second["data"]["issue"].as_object_mut().unwrap().remove("comments");
    let fake = Fake::new(vec![response(first.clone()),response(second.clone()),response(first),response(second)]);
    let make = || client(fake.origin()).with_issue_events(&["issue_created","issue_moved"]).unwrap();
    let mut p = make();
    let updates = p.poll_at(None, WAIT, NOW).unwrap();
    let keys: Vec<_> = updates.iter().map(|u| u.message.as_ref().unwrap().event.as_str()).collect();
    assert_eq!(keys, ["issue_created:issue-1","issue_moved:h1","c1","issue_moved:h2"]);
    assert!(updates.windows(2).all(|a| a[0].id < a[1].id));
    assert_eq!(p.poll_at(Some(updates[1].id), WAIT, NOW).unwrap(), updates[2..]);
    assert!(read_request(&fake)["variables"]["historyAfter"].is_null());
    let second_request = read_request(&fake);
    assert_eq!(second_request["variables"]["historyAfter"], "next");
    assert_eq!(second_request["variables"]["readComments"], false);
    let mut restarted = make();
    assert_eq!(restarted.poll_at(Some(updates[1].id), WAIT, NOW).unwrap(), updates[2..]);
}

#[test]
fn the_creation_fact_precedes_a_comment_in_the_same_millisecond_even_after_restart() {
    let mut first = activities(vec![]);
    let at = "2026-01-01T00:00:00.010Z";
    first["data"]["issue"]["comments"]["nodes"] = json!([comment("c1", at)]);
    let mut next = first.clone();
    next["data"]["issue"]["comments"]["nodes"] = json!([comment("c2", at), comment("c1", at)]);
    let fake = Fake::new(vec![response(first), response(next)]);
    let make = || client(fake.origin()).with_issue_events(&["issue_created"]).unwrap();
    let updates = make().poll_at(None, WAIT, NOW).unwrap();
    assert_eq!(updates[0].message.as_ref().unwrap().event, "issue_created:issue-1");
    assert_eq!(updates[1].message.as_ref().unwrap().event, "c1");
    let more = make().poll_at(Some(updates[1].id), WAIT, NOW).unwrap();
    assert_eq!(more.len(), 1);
    assert_eq!(more[0].message.as_ref().unwrap().event, "c2");
}

#[test]
fn issue_creation_and_moves_require_the_same_human_and_a_real_transition() {
    let valid = moved("history","2026-01-01T00:00:00.100Z");
    let mut nodes = Vec::new();
    for (path, value) in [
        ("/actor/id",json!("someone")), ("/actor",Value::Null),
        ("/botActor",json!({"id":"app"})), ("/fromState",Value::Null),
        ("/toState/id",json!("queued")), ("/createdAt",json!("2025-12-31T23:30:00Z")),
        ("/id",json!("")),
    ] {
        let mut changed = valid.clone();
        *changed.pointer_mut(path).unwrap() = value;
        nodes.push(changed);
    }
    let mut data = activities(nodes);
    data["data"]["issue"]["creator"]["id"] = json!("someone");
    let fake = Fake::new(vec![response(data)]);
    let mut p = client(fake.origin()).with_issue_events(&["issue_created","issue_moved"]).unwrap();
    assert!(p.poll_at(None, WAIT, NOW).unwrap().is_empty());
}

#[test]
fn an_issue_entering_the_selected_project_does_not_replay_earlier_activity() {
    let mut transfer = moved("transfer","2026-01-01T00:00:00.200Z");
    transfer["toProject"] = json!({"id":"p"});
    transfer["actor"]["id"] = json!("another-person");
    let mut data = activities(vec![moved("after","2026-01-01T00:00:00.300Z"),
        transfer, moved("before","2026-01-01T00:00:00.100Z")]);
    data["data"]["issue"]["comments"]["nodes"] = json!([comment("old","2026-01-01T00:00:00.150Z")]);
    let fake = Fake::new(vec![response(data)]);
    let mut p = client(fake.origin()).with_selection(Some("t"),Some("p")).unwrap()
        .with_issue_events(&["issue_created","issue_moved"]).unwrap();
    let updates = p.poll_at(None, WAIT, NOW).unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].message.as_ref().unwrap().event, "issue_moved:after");
}

#[test]
fn changed_scope_and_incomplete_history_never_publish_the_first_page() {
    let mut first = activities(vec![moved("h1","2026-01-01T00:00:00.100Z")]);
    first["data"]["issue"]["history"]["pageInfo"] = json!({"hasNextPage":true,"endCursor":"n"});
    for (path, value, error) in [
        ("/data/viewer/id",json!("other-login"),PollError::Unauthorized),
        ("/data/issue/team/id",json!("other-team"),PollError::Unauthorized),
        ("/data/issue/project",Value::Null,PollError::Unauthorized),
        ("/data/issue/history/pageInfo",Value::Null,PollError::Unavailable),
        ("/data/issue/history/pageInfo/endCursor",json!("n"),PollError::Unavailable),
    ] {
        let mut next = first.clone();
        *next.pointer_mut(path).unwrap() = value;
        let fake = Fake::new(vec![response(first.clone()),response(next),response(activities(vec![]))]);
        let mut p = client(fake.origin()).with_selection(Some("t"),Some("p")).unwrap()
            .with_issue_events(&["issue_created","issue_moved"]).unwrap();
        assert_eq!(p.poll_at(None, WAIT, NOW), Err(error));
        let accepted = p.poll_at(None, WAIT, NOW).unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].message.as_ref().unwrap().event, "issue_created:issue-1");
    }
}

#[test]
fn activity_redelivery_checks_the_local_watch_again() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    let active = Arc::new(AtomicBool::new(true));
    let authorized = active.clone();
    let fake = Fake::new(vec![response(activities(vec![]))]);
    let mut p = client(fake.origin()).with_issue_events(&["issue_created"]).unwrap()
        .with_send_scope(move || authorized.load(Ordering::SeqCst));
    assert_eq!(p.poll_at(None, WAIT, NOW).unwrap().len(), 1);
    active.store(false, Ordering::SeqCst);
    assert_eq!(p.poll_at(None, WAIT, NOW), Err(PollError::Unauthorized));
}

#[test]
fn only_linear_or_loopback() {
    let valid =
        |token, origin| Linear::new(token, "workspace-1", "issue-1", "ada", origin).is_some();
    assert!(valid("fixture", Origin::Provider("api.linear.app")));
    assert!(!valid(
        "fixture",
        Origin::Provider("api.linear.app.example")
    ));
    assert!(!valid("fixture\r\nX:", Origin::Loopback(1)));
}

#[test]
fn pages_newest_first_deliver_oldest_first_and_replay_until_ack() {
    let newest = comment("2", "2026-01-01T00:00:00.200Z");
    let first = response(page(vec![newest.clone()], true, "cursor-1"));
    let last = response(page(
        vec![comment("1", "2026-01-01T00:00:00.100Z")],
        false,
        "cursor-2",
    ));
    let fake = Fake::new(vec![
        first,
        last,
        response(page(vec![newest], false, "cursor-1")),
    ]);
    let mut p = client(fake.origin());
    assert_eq!((p.origin(), p.account()), ("linear", "workspace-1"));
    let updates = p.poll_at(None, WAIT, NOW).unwrap();
    assert_eq!(updates.len(), 2);
    assert!(updates[0].id < updates[1].id);
    assert_eq!(updates[0].message.as_ref().unwrap().text, "comment 1");
    let message = updates[1].message.as_ref().unwrap();
    assert_eq!(message.event, "2");
    assert_eq!(message.text, "comment 2");
    assert_eq!(message.sender.as_ref().unwrap().id, "ada");
    assert_eq!(message.thread, "issue-1");
    assert_eq!(message.sent_at, NOW);
    assert_eq!(read_request(&fake)["variables"]["first"], 50);
    assert_eq!(read_request(&fake)["variables"]["after"], "cursor-1");
    assert_eq!(
        p.poll_at(Some(updates[0].id), WAIT, NOW).unwrap(),
        updates[1..]
    );
    assert!(
        p.poll_at(Some(updates[1].id), WAIT, NOW)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn missing_and_repeated_cursors_fail_closed() {
    let one = comment("1", "2026-01-01T00:00:00.100Z");
    let mut broken = page(vec![one.clone()], false, "end");
    broken["data"]["issue"]["comments"]["pageInfo"] = Value::Null;
    let repeated = response(page(vec![one], true, "cursor-1"));
    let fake = Fake::new(vec![response(broken), repeated.clone(), repeated]);
    let mut p = client(fake.origin());
    assert_eq!(p.poll_at(None, WAIT, NOW), Err(PollError::Unavailable));
    assert_eq!(p.poll_at(None, WAIT, NOW), Err(PollError::Unavailable));
}

#[test]
fn unauthorized_stale_or_wrong_workspace_yields_nothing() {
    let mut other = comment("1", "2026-01-01T00:00:00Z");
    let mut wrong = page(vec![other.clone()], false, "");
    wrong["data"]["viewer"]["organization"]["id"] = "owners-other-linear".into();
    other["user"]["id"] = "intruder".into();
    let old = comment("2", "2025-12-31T23:38:00Z");
    let fake = Fake::new(vec![
        response(wrong),
        response(page(vec![old, other], false, "")),
    ]);
    let mut p = client(fake.origin());
    assert_eq!(p.poll_at(None, WAIT, NOW), Err(PollError::Unauthorized));
    assert!(p.poll_at(None, WAIT, NOW).unwrap().is_empty());
}

#[test]
fn verify_raw_signature_then_time_scope_author_and_kind() {
    let p = client(Origin::Loopback(1));
    let payload = json!({"type":"Comment","action":"create","webhookTimestamp":NOW*1000,
        "organizationId":"workspace-1","actor":{"id":"ada","type":"user"},
        "data":{"issueId":"issue-1","id":"2","userId":"ada","createdAt":"2026-01-01T00:00:00.200Z","body":"comment 2"}});
    let body = payload.to_string();
    let sign = |s: &str| {
        let mut h = Hmac::<Sha256>::new_from_slice(b"fixture").unwrap();
        h.update(s.as_bytes());
        format!("{:x}", h.finalize().into_bytes())
    };
    let check =
        |body: &str, signature: &str, now| p.webhook(b"fixture", body.as_bytes(), signature, now);
    let sig = sign(&body);
    let event = check(&body, &sig, NOW).unwrap();
    assert_eq!(event.event, "2");
    assert_eq!(event.thread, "issue-1");
    assert_eq!(event.sender.unwrap().id, "ada");
    assert_eq!(event.text, "comment 2");
    assert!(check(&body, "", NOW).is_none());
    assert!(check(&(body.clone() + " "), &sig, NOW).is_none());
    for now in [NOW - 301, NOW + 301] {
        assert!(check(&body, &sig, now).is_none());
    }
    for field in [
        "/organizationId",
        "/actor/id",
        "/data/userId",
        "/data/issueId",
        "/type",
        "/action",
        "/webhookTimestamp",
    ] {
        let mut bad = payload.clone();
        *bad.pointer_mut(field).unwrap() = "other".into();
        let bad = bad.to_string();
        assert!(check(&bad, &sign(&bad), NOW).is_none());
    }
    let huge = " ".repeat((8 << 20) + 1) + &body;
    assert!(check(&huge, &sign(&huge), NOW).is_none());
}

#[test]
fn scope_is_fresh_for_every_reply_including_workspace_only_watches() {
    let mut scope = page(vec![], false, "");
    scope["data"]["issue"]["team"] = json!({"id":"t"});
    scope["data"]["issue"]["project"] = json!({"id":"p"});
    for (path, replacement) in [
        ("/data/viewer/organization/id", json!("workspace-2")),
        ("/data/viewer/id", json!("ada")),
        ("/data/issue/id", json!("issue-2")),
        ("/data/issue/team/id", json!("other")),
        ("/data/issue/project/id", json!("other")),
        ("/data/issue/project", Value::Null),
    ] {
        let mut changed = scope.clone();
        *changed.pointer_mut(path).unwrap() = replacement;
        let fake = Fake::new(vec![
            response(scope.clone()),
            response(json!({"data":{"commentCreate":{"success":true,"comment":{"id":"ok"}}}})),
            response(changed),
        ]);
        let filters = if path.contains("organization") { (None, None) } else { (Some("t"), Some("p")) };
        let mut p = client(fake.origin()).with_selection(filters.0, filters.1).unwrap().with_send_scope(|| true);
        assert_eq!(p.send("issue-1", "allowed"), Sent::Accepted("ok".into()));
        assert_eq!(p.send("issue-1", "held"), Sent::Refused);
        for operation in ["query IssueScope", "mutation CommentCreate", "query IssueScope"] {
            let req = read_request(&fake);
            assert!(req["query"].as_str().unwrap().contains(operation));
            if operation.starts_with("query") {
                assert_eq!(req["variables"], json!({"id":"issue-1"}));
            }
        }
    }
}

#[test]
fn scope_read_errors_and_unlinked_watch_never_send_a_mutation() {
    let valid = page(vec![], false, "");
    let mut partial = valid.clone();
    partial["errors"] = json!([{"message":"fixture"}]);
    let fake = Fake::new(vec![None, response(partial), response(json!({"data":{}})),
        response(json!({"errors":[{"extensions":{"code":"RATELIMITED"}}]})), response(valid)]);
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let watch = active.clone();
    let mut p = client(fake.origin()).with_send_scope(move || watch.load(std::sync::atomic::Ordering::SeqCst));
    for index in 0..5 {
        if index == 4 {
            active.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        assert_eq!(p.send("issue-1", "held"), Sent::NotSent);
        assert!(read_request(&fake)["query"].as_str().unwrap().contains("query IssueScope"));
        if index == 3 {
            assert_eq!(p.last_send(), Some(&SendDetail::RateLimited(Duration::from_secs(1))));
        } else {
            assert_eq!(p.last_send(), None);
        }
    }
}

#[test]
fn selected_issue_needs_its_project_even_without_a_host_callback() {
    let mut scope = page(vec![], false, "");
    scope["data"]["issue"]["project"] = Value::Null;
    let fake = Fake::new(vec![response(scope)]);
    let mut p = client(fake.origin()).with_selection(None, Some("p")).unwrap();
    assert_eq!(p.send("issue-1", "held"), Sent::Refused);
    assert!(read_request(&fake)["query"].as_str().unwrap().contains("query IssueScope"));
}

#[test]
fn send_accepted() {
    let fake = Fake::new(vec![response(
        json!({"data":{"commentCreate":{"success":true,"comment":{"id":"receipt"}}}}),
    )]);
    let mut p = client(fake.origin());
    assert_eq!(p.send("elsewhere", "hi"), Sent::Refused);
    assert_eq!(p.send("issue-1", "hi"), Sent::Accepted("receipt".into()));
    let request = read_request(&fake);
    assert!(request["query"].as_str().unwrap().contains("commentCreate"));
    assert_eq!(
        request["variables"]["input"],
        json!({"issueId":"issue-1","body":"hi"})
    );
    assert_eq!(p.last_send(), None);
}

#[test]
fn send_refused_reports_safe_provider_code() {
    let fake = Fake::new(vec![response(
        json!({"errors":[{"message":"fixture","extensions":{"code":"FORBIDDEN"}}]}),
    )]);
    let mut p = client(fake.origin());
    assert_eq!(p.send("issue-1", "hi"), Sent::Refused);
    assert_eq!(p.last_send(), Some(&SendDetail::ProviderCode("FORBIDDEN")));
}

#[test]
fn send_cut_answer_unknown() {
    let fake = Fake::new(vec![None]);
    assert_eq!(client(fake.origin()).send("issue-1", "hi"), Sent::Unknown);
    assert_eq!(read_request(&fake)["variables"]["input"]["body"], "hi");
}

#[test]
fn send_never_left() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = Origin::Loopback(listener.local_addr().unwrap().port());
    drop(listener);
    assert_eq!(client(origin).send("issue-1", "hi"), Sent::NotSent);
}

#[test]
fn incomplete_mutation_is_unknown() {
    let fake = Fake::new(vec![
        response(json!({"data":{"commentCreate":{"success":true,"comment":null}}})),
        response(json!({"errors":[{"message":"timeout"}]})),
    ]);
    let mut p = client(fake.origin());
    for _ in 0..2 {
        assert_eq!(p.send("issue-1", "hi"), Sent::Unknown);
    }
}

#[test]
fn rate_limit_status_and_graphql_code_surface_retry_time() {
    let fake = Fake::new(vec![
        reply(429, "Retry-After: 7\r\n", "{}"),
        reply(
            400,
            "Retry-After: 8\r\n",
            r#"{"errors":[{"extensions":{"code":"RATELIMITED"}}]}"#,
        ),
    ]);
    let mut p = client(fake.origin());
    assert_eq!(
        p.poll(None, WAIT),
        Err(PollError::RateLimited(Duration::from_secs(7)))
    );
    assert_eq!(p.send("issue-1", "hi"), Sent::NotSent);
    assert_eq!(
        p.last_send(),
        Some(&SendDetail::RateLimited(Duration::from_secs(8)))
    );
}

#[test]
fn one_comment_returns_one_update_and_duplicate_is_stable() {
    let one = comment("1", "2026-01-01T00:00:00.123Z");
    let fake = Fake::new(vec![response(page(vec![one.clone(), one], false, "end"))]);
    let mut p = client(fake.origin());
    let updates = p.poll_at(None, WAIT, NOW).unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].message.as_ref().unwrap().event, "1");
    assert_eq!(p.poll_at(None, WAIT, NOW).unwrap(), updates);
}

#[test]
fn newly_arrived_comment_in_same_millisecond_survives_the_cursor() {
    let previous = comment("z", "2026-01-01T00:00:00.123Z");
    let later = comment("a", "2026-01-01T00:00:00.123Z");
    let fake = Fake::new(vec![
        response(page(vec![previous.clone()], false, "end")),
        response(page(vec![later, previous], false, "end")),
    ]);
    let mut p = client(fake.origin());
    let updates = p.poll_at(None, WAIT, NOW).unwrap();
    let next = p.poll_at(Some(updates[0].id), WAIT, NOW).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].message.as_ref().unwrap().event, "a");
}

#[test]
fn pending_redelivery_cannot_bypass_freshness_check() {
    let one = comment("1", "2026-01-01T00:00:00.123Z");
    let page = response(page(vec![one], false, "end"));
    let fake = Fake::new(vec![page.clone(), page]);
    let mut p = client(fake.origin());
    assert_eq!(p.poll_at(None, WAIT, NOW).unwrap().len(), 1);
    assert!(p.poll_at(None, WAIT, NOW + 301).unwrap().is_empty());
}

#[test]
fn graphql_auth_denied_or_partial_issue_never_delivers() {
    let mut partial = page(vec![comment("x", "2026-01-01T00:00:00Z")], false, "");
    partial["errors"] = json!([{"message":"some fields unavailable"}]);
    let fake = Fake::new(vec![
        response(json!({"errors":[{"extensions":{"type":"AuthenticationError"}}]})),
        response(partial),
    ]);
    let mut p = client(fake.origin());
    assert_eq!(p.poll_at(None, WAIT, NOW), Err(PollError::Unauthorized));
    assert_eq!(p.poll_at(None, WAIT, NOW), Err(PollError::Unavailable));
}

#[test]
fn unsuccessful_mutation_or_http_denial_is_refused() {
    let fake = Fake::new(vec![
        response(json!({"data":{"commentCreate":{"success":false}}})),
        reply(403, "", "{}"),
    ]);
    let mut p = client(fake.origin());
    assert_eq!(p.send("issue-1", "hi"), Sent::Refused);
    assert_eq!(
        p.last_send(),
        Some(&SendDetail::ProviderCode("commentCreate.success=false"))
    );
    assert_eq!(p.send("issue-1", "hi"), Sent::Refused);
    assert_eq!(p.last_send(), Some(&SendDetail::Refused(403)));
}

#[test]
fn review_gateway_error_does_not_authorize_resend() {
    let fake = Fake::new(vec![reply(
        503,
        "",
        r#"{"errors":[{"extensions":{"code":"RATELIMITED"}}]}"#,
    )]);
    let mut p = client(fake.origin());
    assert_eq!(p.send("issue-1", "hi"), Sent::Unknown);
    assert_eq!(p.last_send(), None);
    read_request(&fake);
}

#[test]
fn review_no_echoed_or_malformed_receipt() {
    for receipt in ["fixture", "x\ny", "Bearer fixture"] {
        let fake = Fake::new(vec![response(
            json!({"data":{"commentCreate":{"success":true,"comment":{"id":receipt}}}}),
        )]);
        assert_eq!(client(fake.origin()).send("issue-1", "hi"), Sent::Unknown);
    }
}

#[test]
fn review_no_partial_page_sequence() {
    let fake = Fake::new(
        (0..10)
            .map(|i| {
                response(page(
                    vec![comment(&i.to_string(), "2026-01-01T00:00:00Z")],
                    true,
                    &format!("c{i}"),
                ))
            })
            .collect(),
    );
    assert_eq!(
        client(fake.origin()).poll_at(None, WAIT, NOW),
        Err(PollError::Unavailable)
    );
}

#[test]
fn selection_checks_team_and_project_before_offering_a_comment() {
    for (team,project,ok) in [("t1","p1",true),("t2","p1",false),("t1","p2",false)] {
        let mut v=page(vec![comment("1","2026-01-01T00:00:00.100Z")],false,"cursor");
        v["data"]["issue"]["team"]=json!({"id":team});
        v["data"]["issue"]["project"]=json!({"id":project});
        let fake=Fake::new(vec![response(v)]);
        let mut p=client(fake.origin()).with_selection(Some("t1"),Some("p1")).unwrap();
        let updates=p.poll_at(None,WAIT,NOW);
        if ok {assert_eq!(updates.unwrap().len(),1);}
        else {assert!(matches!(updates,Err(PollError::Unauthorized)));}
        assert!(read_request(&fake)["query"].as_str().unwrap().contains("project { id }"));
    }
}
