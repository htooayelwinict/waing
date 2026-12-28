#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{Host, ingress::*, open, outbox::*, pairing::*, turns::Audience::Owner};
use waing_bots_wire::Actor;
use std::os::unix::fs::PermissionsExt;
fn setup() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("room", "b").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("room", &Owner, "p", true, 0).unwrap();
    (d, h)
}
fn event() -> Event<'static> {
    Event {
        actor: Actor {
            bot: "b".into(),
            grant_revision: 1,
            host: "machine".into(),
            origin: "slack".into(),
            person: "p".into(),
            policy_revision: 1,
            role: "member".into(),
            tenant: "team".into(),
        },
        room: "room",
        account: "acct",
        installation: "app",
        device: "d",
        thread: "thread",
        id: "e",
        body: "hello",
        expires: 20000,
    }
}
fn receive(h: &Host, e: &Event) -> Ack {
    h.receive(e, &event(), 1, Gate::Ready).unwrap()
}
#[test]
fn replay() {
    let (d, h) = setup();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let h = h.clone();
            std::thread::spawn(move || receive(&h, &event()))
        })
        .collect();
    let acks: Vec<_> = handles.into_iter().map(|t| t.join().unwrap()).collect();
    drop(h);
    let h = open(d.path()).unwrap();
    let ack = receive(&h, &event());
    assert_eq!(h.pending("room", &Owner).unwrap(), [(1, "hello".into())]);
    assert_eq!(acks.iter().filter(|x| **x == Ack::Received(1)).count(), 1);
    assert_eq!(ack, Ack::Duplicate(1));
}
#[test]
fn altered() {
    let (_d, h) = setup();
    receive(&h, &event());
    assert_eq!(
        receive(
            &h,
            &Event {
                body: "changed",
                ..event()
            }
        ),
        Ack::Denied
    );
}
#[test]
fn deadline() {
    let (_d, h) = setup();
    assert_eq!(
        h.receive(&event(), &event(), 10001, Gate::Ready).unwrap(),
        Ack::Expired
    );
    assert_eq!(
        h.receive(&event(), &event(), 10000, Gate::Ready).unwrap(),
        Ack::Received(1)
    );
}
#[test]
fn unsupported() {
    let (_d, h) = setup();
    assert_eq!(
        h.receive(&event(), &event(), 1, Gate::Unsupported).unwrap(),
        Ack::Unsupported
    );
    assert_eq!(
        h.receive(&event(), &event(), 1, Gate::Unavailable).unwrap(),
        Ack::Unavailable
    );
    assert!(h.pending("room", &Owner).unwrap().is_empty());
}
#[test]
fn changed() {
    let (_d, h) = setup();
    receive(&h, &event());
    for current in [
        Event {
            device: "other",
            ..event()
        },
        Event {
            account: "other",
            ..event()
        },
        Event {
            installation: "other",
            ..event()
        },
    ] {
        assert_eq!(
            h.send_reply(&event(), &current, 2, || panic!(
                "changed binding dispatched"
            ))
            .unwrap(),
            Reply::Denied
        );
    }
}
#[test]
fn revoked() {
    let (_d, h) = setup();
    receive(&h, &event());
    h.membership("room", &Owner, "p", false, 2).unwrap();
    assert_eq!(
        h.send_reply(&event(), &event(), 2, || panic!("revoked dispatched"))
            .unwrap(),
        Reply::Denied
    );
}
#[test]
fn expired_reply() {
    let (_d, h) = setup();
    receive(&h, &event());
    assert_eq!(
        h.send_reply(&event(), &event(), 20000, || panic!("expired dispatched"))
            .unwrap(),
        Reply::Expired
    );
}
#[test]
fn unknown() {
    let (d, h) = setup();
    receive(&h, &event());
    let mut count = 0;
    let first = h
        .send_reply(&event(), &event(), 2, || {
            count += 1;
            None
        })
        .unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    let next = h
        .send_reply(&event(), &event(), 3, || {
            count += 1;
            Some("r".into())
        })
        .unwrap();
    assert_eq!((count, first, next), (1, Reply::Unknown, Reply::Unknown));
    assert_eq!(
        h.confirm_reply(&event(), "r").unwrap(),
        Reply::Delivered("r".into())
    );
    assert_eq!(
        h.send_reply(&event(), &event(), 4, || panic!()).unwrap(),
        Reply::Delivered("r".into())
    );
}
#[test]
fn reconcile() {
    let (_d, h) = setup();
    receive(&h, &event());
    assert_eq!(h.confirm_reply(&event(), "early").unwrap(), Reply::Denied);
    assert_eq!(
        h.send_reply(&event(), &event(), 2, || Some("r".into()))
            .unwrap(),
        Reply::Delivered("r".into())
    );
    assert_eq!(h.confirm_reply(&event(), "other").unwrap(), Reply::Denied);
}
#[test]
fn telegram() {
    assert_eq!(
        telegram_role("app", "p", "o", &[("app", "p")]),
        Some("member")
    );
    assert_eq!(telegram_role("wrong", "p", "o", &[("app", "p")]), None);
}
#[test]
fn lark() {
    assert!(drop_lark_card("refused", "prompt_not_pending"));
    assert!(!drop_lark_card("unknown", "prompt_not_pending"));
}
#[test]
fn slack() {
    assert_eq!(slack_step(true, true, false, false), Mute::Silence);
    assert_eq!(slack_step(true, true, true, false), Mute::UnmuteAndSend);
    assert_eq!(slack_step(true, false, true, true), Mute::Send);
}
#[test]
fn discord() {
    assert_eq!(
        discord_gate("12345678901234567", 404, None),
        Gate::Unsupported
    );
    assert_eq!(discord_gate("bad", 200, None), Gate::Denied);
    assert_eq!(
        discord_gate("12345678901234567", 404, Some("missing")),
        Gate::Unavailable
    );
}
#[test]
fn github() {
    assert_eq!(pr_gate(true, true, 1), Gate::Denied);
    assert_eq!(pr_gate(false, true, 1), Gate::Ready);
}
#[test]
fn linear() {
    assert_eq!(linear_refresh(&[("a", true), ("b", false)]), ["a"]);
}
#[test]
fn google() {
    assert_eq!(pick_account(&["a", "b"], None), None);
    assert_eq!(pick_account(&["a", "b"], Some("b")), Some("b"));
    assert_eq!(pick_account(&["a"], Some("b")), None);
}
#[test]
fn webhook() {
    let id = "wh_1234567890123456";
    assert_eq!(hook_gate(id, "p", false), Gate::Denied);
    assert_eq!(
        hook_gate(id, "webhook:wh_1234567890123456", true),
        Gate::Denied
    );
    assert_eq!(
        hook_gate(id, "webhook:wh_1234567890123456", false),
        Gate::Ready
    );
}
#[test]
fn composio() {
    assert_eq!(composio_gate("b", "orca-bot-a"), Gate::Denied);
    assert_eq!(composio_gate("b", "orca-bot-b"), Gate::Ready);
}
#[test]
fn mcp() {
    assert_eq!(host_tools(Caller::PairedAgent), Gate::Denied);
    assert_eq!(host_tools(Caller::LocalCli), Gate::Denied);
    assert_eq!(host_tools(Caller::Person), Gate::Ready);
}
#[test]
fn phone() {
    assert_eq!(own_phone(true, true, true, "d"), None);
    assert_eq!(own_phone(true, false, true, "d"), Some("d"));
    assert_eq!(own_phone(true, false, false, "d"), None);
}
#[test]
fn link() {
    assert_eq!(
        deep_link(Some("item"), Some("thread")),
        Target::Item("item")
    );
}
#[test]
fn github_owner() {
    assert!(!pr_opened("p", true, false, &[], &[]));
    assert!(pr_opened("p", true, true, &[], &[]));
    assert!(!pr_opened("p", true, true, &[], &["p"]));
    assert!(!pr_opened("p", false, true, &[], &[]));
}
#[test]
fn gmail_labels() {
    assert!(!labels_allowed(&["Label"], &[" label "]));
    assert!(!labels_allowed(&["spam"], &[]));
    assert!(labels_allowed(&["important"], &["inbox"]));
}
#[test]
fn calendar() {
    assert_eq!(
        recurrence("FREQ=WEEKLY").as_deref(),
        Some("RRULE:FREQ=WEEKLY")
    );
    assert_eq!(
        recurrence("RDATE;VALUE=DATE:20261210").as_deref(),
        Some("RDATE;VALUE=DATE:20261210")
    );
    assert_eq!(recurrence("a\nb"), None);
}
#[test]
fn computer() {
    assert_eq!(share_computer("d", true, true, true, false), None);
    assert_eq!(share_computer("d", true, true, false, true), None);
    assert_eq!(share_computer("d", true, true, false, false), Some("d"));
}
#[test]
fn rosters() {
    let mut calls = vec![];
    let rows = read_rosters(&["a", "b", "c"], &["a", "b"], |id, without_chats| {
        calls.push((id, without_chats));
        (id == "a").then(Vec::new)
    });
    assert_eq!(rows, [("a", Some(vec![])), ("b", None)]);
    assert_eq!(calls, [("a", true), ("b", true)]);
}
#[test]
fn refusal() {
    assert_eq!(remote_failure("bot_not_found", None), Submission::Refused);
    assert_eq!(remote_failure("timeout", None), Submission::Unknown);
    assert_eq!(remote_failure("other", Some(false)), Submission::Refused);
}
#[test]
fn refused_restart() {
    let (d, h) = setup();
    receive(&h, &event());
    let reply = h
        .submit(&event(), &event(), 1, || Submission::Refused)
        .unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(reply, Reply::Refused);
    assert_eq!(
        h.submit(&event(), &event(), 2, || panic!()).unwrap(),
        Reply::Refused
    );
    assert_eq!(h.confirm_reply(&event(), "r").unwrap(), Reply::Denied);
}


// W7B-K3 planned regression: a send whose receipt is unknown remains pending
// for reconciliation. The private provider callback needed to observe a real
// remote receipt is intentionally not exposed to this public host fixture.
#[test]
fn w7b_k3_unknown_send_is_not_replayed_after_restart() {
    let (d, h) = setup();
    receive(&h, &event());
    assert_eq!(h.send_reply(&event(), &event(), 2, || None).unwrap(), Reply::Unknown);
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.send_reply(&event(), &event(), 3, || panic!("unknown send replayed")).unwrap(), Reply::Unknown);
}
